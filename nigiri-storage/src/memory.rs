//! SQLite-backed durable memory facts, scoped to the user or a project.
//!
//! One database at `<state_dir>/memory.db`, shared by every frontend and the
//! CLI. All writes go through this module, so budgets and slug ids apply
//! everywhere. Facts are ranked with FTS5 bm25, with a substring fallback for
//! queries FTS5 cannot tokenize.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::plans::generate_slug;

pub const DEFAULT_PROJECT_CHAR_LIMIT: usize = 2_200;
pub const DEFAULT_USER_CHAR_LIMIT: usize = 1_375;
pub const SOURCE_AGENT: &str = "agent";
pub const SOURCE_REVIEW: &str = "review";
pub const SOURCE_MIGRATED: &str = "migrated";

const DB_FILE: &str = "memory.db";
const SLUG_RETRIES: usize = 16;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const MAX_TAG_CHARS: usize = 64;
const MAX_SEARCH_LIMIT: usize = 100;
const LEGACY_DIR: &str = "memories";
const PROJECTS_DIR: &str = "projects";
const THOUSANDS_SEP_STRIDE: usize = 3;
const SEARCH_FALLBACK_LIMIT: usize = 50;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS facts (
  id          TEXT PRIMARY KEY,
  scope       TEXT NOT NULL CHECK (scope IN ('user', 'project')),
  project_id  TEXT,
  title       TEXT NOT NULL,
  content     TEXT NOT NULL,
  tags        TEXT NOT NULL DEFAULT '[]',
  source      TEXT NOT NULL,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL,
  version     INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS facts_scope_project ON facts(scope, project_id);
CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(
  title, content, tags, content='facts', content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS facts_ai AFTER INSERT ON facts BEGIN
  INSERT INTO facts_fts(rowid, title, content, tags)
  VALUES (new.rowid, new.title, new.content, new.tags);
END;
CREATE TRIGGER IF NOT EXISTS facts_ad AFTER DELETE ON facts BEGIN
  INSERT INTO facts_fts(facts_fts, rowid, title, content, tags)
  VALUES ('delete', old.rowid, old.title, old.content, old.tags);
END;
CREATE TRIGGER IF NOT EXISTS facts_au AFTER UPDATE ON facts BEGIN
  INSERT INTO facts_fts(facts_fts, rowid, title, content, tags)
  VALUES ('delete', old.rowid, old.title, old.content, old.tags);
  INSERT INTO facts_fts(rowid, title, content, tags)
  VALUES (new.rowid, new.title, new.content, new.tags);
END;
CREATE TABLE IF NOT EXISTS migrations (
  project_id TEXT PRIMARY KEY,
  done_at    TEXT NOT NULL
);
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    User,
    Project,
}

impl Scope {
    pub const ALL: [Scope; 2] = [Scope::User, Scope::Project];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            _ => None,
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub id: String,
    pub scope: Scope,
    pub project_id: Option<String>,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub source: String,
    pub created_at: String,
    pub updated_at: String,
    pub version: i64,
}

#[derive(Debug, Clone)]
pub struct NewFact<'a> {
    pub scope: Scope,
    pub project_id: Option<&'a str>,
    pub title: &'a str,
    pub content: &'a str,
    pub tags: &'a [String],
    pub source: &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct FactPatch {
    pub title: Option<String>,
    pub content: Option<String>,
    pub tags: Option<Vec<String>>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    pub project_chars: usize,
    pub user_chars: usize,
}

impl Default for MemoryLimits {
    fn default() -> Self {
        Self {
            project_chars: DEFAULT_PROJECT_CHAR_LIMIT,
            user_chars: DEFAULT_USER_CHAR_LIMIT,
        }
    }
}

impl MemoryLimits {
    pub fn for_scope(self, scope: Scope) -> usize {
        match scope {
            Scope::User => self.user_chars,
            Scope::Project => self.project_chars,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RecallScopes {
    pub user: bool,
    pub project: bool,
}

impl Default for RecallScopes {
    fn default() -> Self {
        Self {
            user: true,
            project: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("memory not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    OverBudget(Box<BudgetError>),
    #[error("slug collision after {SLUG_RETRIES} attempts")]
    SlugCollision,
}

#[derive(Debug, Clone)]
pub struct BudgetError {
    pub scope: Scope,
    pub used: usize,
    pub limit: usize,
    current: String,
}

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} memory would be {}/{} chars, over the {} char budget. Consolidate with the memory tool (update or delete existing facts) and try again. Current facts:\n{}",
            self.scope, self.used, self.limit, self.limit, self.current
        )
    }
}

impl BudgetError {
    fn new(scope: Scope, used: usize, limit: usize, current: String) -> Self {
        Self {
            scope,
            used,
            limit,
            current,
        }
    }
}

pub struct MemoryStore {
    conn: Mutex<Connection>,
    limits: MemoryLimits,
    state_dir: PathBuf,
}

impl MemoryStore {
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, MemoryError> {
        Self::open_with_limits(state_dir, MemoryLimits::default())
    }

    pub fn open_with_limits(
        state_dir: impl AsRef<Path>,
        limits: MemoryLimits,
    ) -> Result<Self, MemoryError> {
        let store = Self::open_raw(state_dir, None, limits)?;
        if let Ok(cwd) = std::env::current_dir() {
            store.migrate_project(&cwd)?;
        }
        Ok(store)
    }

    /// Opens the store for the project rooted at `cwd` and imports any legacy
    /// markdown notes on first use.
    pub fn open_for_project(
        state_dir: impl AsRef<Path>,
        cwd: &Path,
        limits: MemoryLimits,
    ) -> Result<Self, MemoryError> {
        Self::open_for_project_with_db(state_dir, None, cwd, limits)
    }

    /// Like [`Self::open_for_project`], with an optional custom database file
    /// instead of `<state_dir>/memory.db`.
    pub fn open_for_project_with_db(
        state_dir: impl AsRef<Path>,
        db_path: Option<&Path>,
        cwd: &Path,
        limits: MemoryLimits,
    ) -> Result<Self, MemoryError> {
        let store = Self::open_raw(state_dir, db_path, limits)?;
        store.migrate_project(cwd)?;
        Ok(store)
    }

    fn open_raw(
        state_dir: impl AsRef<Path>,
        db_path: Option<&Path>,
        limits: MemoryLimits,
    ) -> Result<Self, MemoryError> {
        let state_dir = state_dir.as_ref().to_path_buf();
        let db_path = db_path.map_or_else(|| state_dir.join(DB_FILE), Path::to_path_buf);
        if let Some(parent) = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
            limits,
            state_dir,
        })
    }

    pub fn limits(&self) -> MemoryLimits {
        self.limits
    }

    pub fn migrate_project(&self, cwd: &Path) -> Result<usize, MemoryError> {
        let project_id = paths::project_id_for(cwd);
        let dir = self
            .state_dir
            .join(PROJECTS_DIR)
            .join(&project_id)
            .join(LEGACY_DIR);
        self.import_legacy(&project_id, &dir)
    }

    /// Imports `*.md` notes from `dir` into the project scope once. The source
    /// files are left untouched.
    pub fn import_legacy(&self, project_id: &str, dir: &Path) -> Result<usize, MemoryError> {
        let mut conn = self.lock();
        let done: Option<String> = conn
            .query_row(
                "SELECT project_id FROM migrations WHERE project_id = ?1",
                [project_id],
                |row| row.get(0),
            )
            .optional()?;
        if done.is_some() {
            return Ok(0);
        }
        let tx = conn.transaction()?;
        let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        files.sort();
        let now = now_rfc3339();
        let mut imported = 0;
        for path in files {
            let Some(content) = read_legacy_file(&path) else {
                continue;
            };
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("memory");
            let (tags, body) = parse_legacy_note(stem, &content);
            let title = stem.to_owned();
            let id = unique_id(&tx)?;
            tx.execute(
                "INSERT INTO facts (id, scope, project_id, title, content, tags, source, created_at, updated_at, version)
                 VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, ?7, ?7, 1)",
                params![
                    id,
                    project_id,
                    title,
                    body.trim(),
                    tags_json(&tags),
                    SOURCE_MIGRATED,
                    now,
                ],
            )?;
            imported += 1;
        }
        tx.execute(
            "INSERT OR REPLACE INTO migrations (project_id, done_at) VALUES (?1, ?2)",
            params![project_id, now],
        )?;
        tx.commit()?;
        Ok(imported)
    }

    pub fn add(&self, fact: NewFact<'_>) -> Result<Fact, MemoryError> {
        let title = fact.title.trim();
        if title.is_empty() {
            return Err(MemoryError::Invalid("title is required".to_owned()));
        }
        let content = fact.content.trim();
        let tags = normalize_tags(fact.tags);
        let project_id = normalize_project_id(fact.scope, fact.project_id)?;
        let source = if fact.source.trim().is_empty() {
            SOURCE_AGENT
        } else {
            fact.source.trim()
        };
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let existing = load_scope(&tx, fact.scope, project_id)?;
        let used = existing
            .iter()
            .map(|fact| fact_chars(&fact.title, &fact.content))
            .sum::<usize>();
        let new_chars = fact_chars(title, content);
        let limit = self.limits.for_scope(fact.scope);
        if used + new_chars > limit {
            return Err(MemoryError::OverBudget(Box::new(BudgetError::new(
                fact.scope,
                used + new_chars,
                limit,
                render_fact_list(&existing),
            ))));
        }
        let id = unique_id(&tx)?;
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO facts (id, scope, project_id, title, content, tags, source, created_at, updated_at, version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 1)",
            params![
                id,
                fact.scope.as_str(),
                project_id,
                title,
                content,
                tags_json(&tags),
                source,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(Fact {
            id,
            scope: fact.scope,
            project_id: project_id.map(str::to_owned),
            title: title.to_owned(),
            content: content.to_owned(),
            tags,
            source: source.to_owned(),
            created_at: now.clone(),
            updated_at: now,
            version: 1,
        })
    }

    pub fn update(&self, id: &str, patch: FactPatch) -> Result<Fact, MemoryError> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let existing = load_fact(&tx, id)?.ok_or_else(|| MemoryError::NotFound(id.to_owned()))?;
        let title = patch
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&existing.title)
            .to_owned();
        let content = patch
            .content
            .as_deref()
            .map(str::trim)
            .unwrap_or(&existing.content)
            .to_owned();
        let tags = match patch.tags {
            Some(tags) => normalize_tags(&tags),
            None => existing.tags.clone(),
        };
        let source = patch
            .source
            .filter(|source| !source.trim().is_empty())
            .unwrap_or_else(|| existing.source.clone());
        let scope_facts = load_scope(&tx, existing.scope, existing.project_id.as_deref())?;
        let used = scope_facts
            .iter()
            .filter(|fact| fact.id != existing.id)
            .map(|fact| fact_chars(&fact.title, &fact.content))
            .sum::<usize>();
        let new_chars = fact_chars(&title, &content);
        let limit = self.limits.for_scope(existing.scope);
        if used + new_chars > limit {
            return Err(MemoryError::OverBudget(Box::new(BudgetError::new(
                existing.scope,
                used + new_chars,
                limit,
                render_fact_list(&scope_facts),
            ))));
        }
        let now = now_rfc3339();
        let version = existing.version + 1;
        tx.execute(
            "UPDATE facts SET title = ?1, content = ?2, tags = ?3, source = ?4, updated_at = ?5, version = ?6 WHERE id = ?7",
            params![
                title,
                content,
                tags_json(&tags),
                source,
                now,
                version,
                existing.id
            ],
        )?;
        tx.commit()?;
        Ok(Fact {
            id: existing.id,
            scope: existing.scope,
            project_id: existing.project_id,
            title,
            content,
            tags,
            source,
            created_at: existing.created_at,
            updated_at: now,
            version,
        })
    }

    pub fn delete(&self, id: &str) -> Result<bool, MemoryError> {
        let conn = self.lock();
        let changed = conn.execute("DELETE FROM facts WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    pub fn get(&self, id: &str) -> Result<Option<Fact>, MemoryError> {
        let conn = self.lock();
        load_fact(&conn, id).map_err(Into::into)
    }

    pub fn list(
        &self,
        scope: Option<Scope>,
        project_id: Option<&str>,
    ) -> Result<Vec<Fact>, MemoryError> {
        let conn = self.lock();
        let mut out = Vec::new();
        for scope in scopes_to_load(scope) {
            if let Some(pid) = project_filter(scope, project_id) {
                out.extend(load_scope(&conn, scope, Some(pid))?);
            } else if scope == Scope::User {
                out.extend(load_scope(&conn, scope, None)?);
            }
        }
        out.sort_by(newest_order);
        Ok(out)
    }

    pub fn search(
        &self,
        query: &str,
        scope: Option<Scope>,
        project_id: Option<&str>,
        tags: &[String],
        limit: usize,
    ) -> Result<Vec<Fact>, MemoryError> {
        let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        let query = query.trim();
        let want_tags = normalize_tags(tags);
        let conn = self.lock();
        if query.is_empty() {
            let mut facts = Vec::new();
            for scope in scopes_to_load(scope) {
                if let Some(pid) = project_filter(scope, project_id) {
                    facts.extend(load_scope(&conn, scope, Some(pid))?);
                } else if scope == Scope::User {
                    facts.extend(load_scope(&conn, scope, None)?);
                }
            }
            facts.retain(|fact| tags_match(fact, &want_tags));
            facts.sort_by(newest_order);
            facts.truncate(limit);
            return Ok(facts);
        }

        let mut facts = fts_search(&conn, query, scope, project_id)?;
        facts.retain(|fact| tags_match(fact, &want_tags));
        if facts.is_empty() {
            facts = substring_search(
                &conn,
                query,
                scope,
                project_id,
                SEARCH_FALLBACK_LIMIT.max(limit),
            )?;
            facts.retain(|fact| tags_match(fact, &want_tags));
        }
        facts.truncate(limit);
        Ok(facts)
    }

    pub fn recall(&self, project_id: &str) -> Result<String, MemoryError> {
        self.recall_scoped(project_id, RecallScopes::default())
    }

    pub fn recall_scoped(
        &self,
        project_id: &str,
        scopes: RecallScopes,
    ) -> Result<String, MemoryError> {
        let conn = self.lock();
        let user = if scopes.user {
            load_scope(&conn, Scope::User, None)?
        } else {
            Vec::new()
        };
        let project = if scopes.project {
            load_scope(&conn, Scope::Project, Some(project_id))?
        } else {
            Vec::new()
        };
        if user.is_empty() && project.is_empty() {
            return Ok(String::new());
        }
        let user_total = user
            .iter()
            .map(|fact| fact_chars(&fact.title, &fact.content))
            .sum::<usize>();
        let project_total = project
            .iter()
            .map(|fact| fact_chars(&fact.title, &fact.content))
            .sum::<usize>();

        let mut out = String::from("## Memory\n\n");
        out.push_str(
            "Facts from previous sessions. Facts here are durable; keep them current\n\
             with the memory tool (search first to avoid duplicates).\n",
        );
        let mut visible: Vec<&Fact> = Vec::new();
        if scopes.user && !user.is_empty() {
            render_scope(
                &mut out,
                "### User (who you are)",
                &user,
                self.limits.user_chars,
                &mut visible,
            );
        }
        if scopes.project && !project.is_empty() {
            render_scope(
                &mut out,
                "### Project (this codebase)",
                &project,
                self.limits.project_chars,
                &mut visible,
            );
        }
        out.push('\n');
        out.push('[');
        let mut usage = Vec::new();
        if scopes.project {
            usage.push(usage_entry(
                "project",
                project_total,
                self.limits.project_chars,
            ));
        }
        if scopes.user {
            usage.push(usage_entry("user", user_total, self.limits.user_chars));
        }
        out.push_str(&usage.join(" · "));
        out.push(']');
        out.push('\n');
        out.push_str("Search all facts with `memory search <query>`");
        let tags = collect_tags(&visible);
        if !tags.is_empty() {
            out.push_str("; tags: ");
            out.push_str(&tags.join(", "));
        }
        out.push('\n');
        Ok(out)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn now_rfc3339() -> String {
    jiff::Timestamp::now().to_string()
}

fn normalize_project_id(
    scope: Scope,
    project_id: Option<&str>,
) -> Result<Option<&str>, MemoryError> {
    match scope {
        Scope::User => Ok(None),
        Scope::Project => project_id
            .filter(|id| !id.trim().is_empty())
            .map(Some)
            .ok_or_else(|| {
                MemoryError::Invalid("project_id is required for project scope".to_owned())
            }),
    }
}

fn scopes_to_load(scope: Option<Scope>) -> Vec<Scope> {
    match scope {
        Some(scope) => vec![scope],
        None => Scope::ALL.to_vec(),
    }
}

fn project_filter(scope: Scope, project_id: Option<&str>) -> Option<&str> {
    match scope {
        Scope::User => None,
        Scope::Project => project_id,
    }
}

fn load_fact(conn: &Connection, id: &str) -> rusqlite::Result<Option<Fact>> {
    conn.query_row(
        "SELECT id, scope, project_id, title, content, tags, source, created_at, updated_at, version
         FROM facts WHERE id = ?1",
        [id],
        row_to_fact,
    )
    .optional()
}

fn load_scope(
    conn: &Connection,
    scope: Scope,
    project_id: Option<&str>,
) -> rusqlite::Result<Vec<Fact>> {
    let sql = if scope == Scope::User {
        "SELECT id, scope, project_id, title, content, tags, source, created_at, updated_at, version
         FROM facts WHERE scope = 'user' ORDER BY updated_at DESC, rowid DESC"
    } else {
        "SELECT id, scope, project_id, title, content, tags, source, created_at, updated_at, version
         FROM facts WHERE scope = 'project' AND project_id = ?1 ORDER BY updated_at DESC, rowid DESC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = if scope == Scope::User {
        stmt.query_map([], row_to_fact)?
    } else {
        stmt.query_map(params![project_id.unwrap_or("")], row_to_fact)?
    };
    rows.collect()
}

fn row_to_fact(row: &Row<'_>) -> rusqlite::Result<Fact> {
    let scope_str: String = row.get(1)?;
    let tags_json: String = row.get(5)?;
    Ok(Fact {
        id: row.get(0)?,
        scope: Scope::parse(&scope_str).unwrap_or(Scope::Project),
        project_id: row.get(2)?,
        title: row.get(3)?,
        content: row.get(4)?,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        source: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        version: row.get(9)?,
    })
}

fn unique_id(tx: &Transaction<'_>) -> Result<String, MemoryError> {
    for _ in 0..SLUG_RETRIES {
        let id = generate_slug();
        let taken: Option<i64> = tx
            .query_row("SELECT 1 FROM facts WHERE id = ?1", [&id], |row| row.get(0))
            .optional()?;
        if taken.is_none() {
            return Ok(id);
        }
    }
    Err(MemoryError::SlugCollision)
}

fn tags_json(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".to_owned())
}

fn normalize_tags(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for tag in raw {
        if let Some(tag) = normalize_tag(tag)
            && !out.contains(&tag)
        {
            out.push(tag);
        }
    }
    out
}

fn normalize_tag(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut last_underscore = true;
    for ch in raw.trim().chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > MAX_TAG_CHARS {
        out = out.chars().take(MAX_TAG_CHARS).collect();
    }
    Some(out)
}

fn fact_chars(title: &str, content: &str) -> usize {
    title.chars().count() + content.chars().count()
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_fact_list(facts: &[Fact]) -> String {
    if facts.is_empty() {
        return "(none)".to_owned();
    }
    let mut sorted: Vec<&Fact> = facts.iter().collect();
    sorted.sort_by(|a, b| newest_order(a, b));
    sorted
        .into_iter()
        .map(|fact| {
            format!(
                "- [{}] {}: {}",
                fact.id,
                fact.title,
                collapse(&fact.content)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn newest_order(a: &Fact, b: &Fact) -> std::cmp::Ordering {
    b.updated_at
        .cmp(&a.updated_at)
        .then_with(|| b.id.cmp(&a.id))
}

fn render_scope<'a>(
    out: &mut String,
    heading: &str,
    facts: &'a [Fact],
    limit: usize,
    visible: &mut Vec<&'a Fact>,
) {
    out.push('\n');
    out.push_str(heading);
    out.push('\n');
    let mut used = 0;
    let mut omitted = 0;
    for fact in facts {
        let chars = fact_chars(&fact.title, &fact.content);
        if used + chars > limit {
            omitted += 1;
            continue;
        }
        used += chars;
        visible.push(fact);
        out.push_str(&format!("- {}: {}\n", fact.title, collapse(&fact.content)));
    }
    if omitted > 0 {
        out.push_str(&format!("- +{omitted} more (use memory search)\n"));
    }
}

fn usage_entry(label: &str, used: usize, limit: usize) -> String {
    let percent = used.saturating_mul(100).checked_div(limit).unwrap_or(0);
    format!(
        "{label} {percent}% — {}/{} chars",
        group_thousands(used),
        group_thousands(limit)
    )
}

fn group_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / THOUSANDS_SEP_STRIDE);
    let first = digits.len() % THOUSANDS_SEP_STRIDE;
    for (index, ch) in digits.chars().enumerate() {
        if index > 0
            && (index == first
                || (index > first && (index - first).is_multiple_of(THOUSANDS_SEP_STRIDE)))
        {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn collect_tags(facts: &[&Fact]) -> Vec<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for fact in facts {
        for tag in &fact.tags {
            *counts.entry(tag.as_str()).or_default() += 1;
        }
    }
    let mut tags: Vec<(&str, usize)> = counts.into_iter().collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    tags.into_iter().map(|(tag, _)| tag.to_owned()).collect()
}

fn tags_match(fact: &Fact, want: &[String]) -> bool {
    want.is_empty() || want.iter().any(|tag| fact.tags.contains(tag))
}

fn fts_query(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.trim_matches(|ch: char| ch == '"' || ch == '\''))
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

fn fts_search(
    conn: &Connection,
    query: &str,
    scope: Option<Scope>,
    project_id: Option<&str>,
) -> rusqlite::Result<Vec<Fact>> {
    let Some(match_query) = fts_query(query) else {
        return Ok(Vec::new());
    };
    let (filter_sql, filter_params) = visibility_filter(scope, project_id, 2);
    let sql = format!(
        "SELECT f.id, f.scope, f.project_id, f.title, f.content, f.tags, f.source, f.created_at, f.updated_at, f.version
         FROM facts_fts JOIN facts f ON f.rowid = facts_fts.rowid
         WHERE facts_fts MATCH ?1 AND {filter_sql}
         ORDER BY bm25(facts_fts), f.updated_at DESC, f.rowid DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&match_query];
    for param in &filter_params {
        params_vec.push(param);
    }
    let rows = stmt.query_map(params_vec.as_slice(), row_to_fact)?;
    rows.collect()
}

fn substring_search(
    conn: &Connection,
    query: &str,
    scope: Option<Scope>,
    project_id: Option<&str>,
    limit: usize,
) -> rusqlite::Result<Vec<Fact>> {
    let (filter_sql, filter_params) = visibility_filter(scope, project_id, 3);
    let sql = format!(
        "SELECT id, scope, project_id, title, content, tags, source, created_at, updated_at, version
         FROM facts WHERE {filter_sql} AND (
           instr(lower(title), lower(?1)) > 0 OR
           instr(lower(content), lower(?1)) > 0 OR
           instr(lower(tags), lower(?1)) > 0
         ) ORDER BY updated_at DESC, rowid DESC LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let limit_i64 = limit as i64;
    let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&query, &limit_i64];
    for param in &filter_params {
        params_vec.push(param);
    }
    let rows = stmt.query_map(params_vec.as_slice(), row_to_fact)?;
    rows.collect()
}

fn visibility_filter(
    scope: Option<Scope>,
    project_id: Option<&str>,
    start_index: usize,
) -> (String, Vec<String>) {
    let placeholder = format!("?{start_index}");
    match (scope, project_id) {
        (Some(Scope::User), _) => ("scope = 'user'".to_owned(), Vec::new()),
        (Some(Scope::Project), Some(pid)) => (
            format!("(scope = 'project' AND project_id = {placeholder})"),
            vec![pid.to_owned()],
        ),
        (Some(Scope::Project), None) => ("1 = 0".to_owned(), Vec::new()),
        (None, Some(pid)) => (
            format!("(scope = 'user' OR (scope = 'project' AND project_id = {placeholder}))"),
            vec![pid.to_owned()],
        ),
        (None, None) => ("scope = 'user'".to_owned(), Vec::new()),
    }
}

fn read_legacy_file(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "memory: skipping unreadable legacy note");
            None
        }
    }
}

fn parse_legacy_note(stem: &str, content: &str) -> (Vec<String>, String) {
    let trimmed = content.trim_start();
    let rest = trimmed.strip_prefix("---\n");
    if let Some(rest) = rest
        && let Some(end) = rest.find("\n---")
    {
        let header = &rest[..end];
        let body = rest[end + 4..].trim_start_matches(['\r', '\n']);
        let header_tags = parse_frontmatter_tags(header);
        if !header_tags.is_empty() {
            return (header_tags, body.trim().to_owned());
        }
    }
    let fallback = normalize_tag(stem).unwrap_or_else(|| "untagged".to_owned());
    (vec![fallback], content.trim().to_owned())
}

fn parse_frontmatter_tags(header: &str) -> Vec<String> {
    let mut raw = Vec::new();
    let mut in_tags = false;
    for line in header.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("tags:") {
            in_tags = true;
            let value = rest.trim();
            if value.starts_with('[') && value.ends_with(']') {
                let inner = value.trim_start_matches('[').trim_end_matches(']');
                raw.extend(
                    inner
                        .split(',')
                        .map(|tag| tag.trim().trim_matches(['"', '\'']).to_owned())
                        .filter(|tag| !tag.is_empty()),
                );
                in_tags = false;
            } else if !value.is_empty() {
                raw.push(value.trim_matches(['"', '\'']).to_owned());
                in_tags = false;
            }
        } else if in_tags {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let item = item.trim().trim_matches(['"', '\'']);
                if !item.is_empty() {
                    raw.push(item.to_owned());
                }
            } else if !trimmed.is_empty() {
                in_tags = false;
            }
        }
    }
    normalize_tags(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "proj-1";
    const OTHER_PROJECT: &str = "proj-2";

    fn store() -> (tempfile::TempDir, MemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path()).unwrap();
        (dir, store)
    }

    fn add(
        store: &MemoryStore,
        scope: Scope,
        project: Option<&str>,
        title: &str,
        content: &str,
    ) -> Fact {
        store
            .add(NewFact {
                scope,
                project_id: project,
                title,
                content,
                tags: &[],
                source: SOURCE_AGENT,
            })
            .unwrap()
    }

    #[test]
    fn custom_db_path_creates_parent_and_keeps_legacy_state_dir() {
        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let db = state.path().join("nested").join("custom.db");
        let store = MemoryStore::open_for_project_with_db(
            state.path(),
            Some(&db),
            project.path(),
            MemoryLimits::default(),
        )
        .unwrap();
        add(&store, Scope::User, None, "Title", "Body");
        drop(store);
        assert!(db.is_file());
        assert!(!state.path().join(DB_FILE).exists());

        let reopened = MemoryStore::open_for_project_with_db(
            state.path(),
            Some(&db),
            project.path(),
            MemoryLimits::default(),
        )
        .unwrap();
        assert_eq!(reopened.list(Some(Scope::User), None).unwrap().len(), 1);
    }

    #[test]
    fn add_get_update_delete_roundtrip() {
        let (_dir, store) = store();
        let fact = add(&store, Scope::Project, Some(PROJECT), "Title", "Body");
        assert_eq!(fact.version, 1);
        assert_eq!(store.get(&fact.id).unwrap().unwrap().title, "Title");

        let updated = store
            .update(
                &fact.id,
                FactPatch {
                    title: Some("New".to_owned()),
                    content: Some("Updated".to_owned()),
                    tags: Some(vec!["Auth Flow".to_owned()]),
                    source: None,
                },
            )
            .unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(updated.tags, vec!["auth_flow"]);
        assert_eq!(updated.created_at, fact.created_at);

        assert!(store.delete(&fact.id).unwrap());
        assert!(store.get(&fact.id).unwrap().is_none());
        assert!(!store.delete(&fact.id).unwrap());
    }

    #[test]
    fn search_ranks_and_filters_by_scope_and_tags() {
        let (_dir, store) = store();
        let a = store
            .add(NewFact {
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "Release branches",
                content: "bump LOG_FORMAT_VERSION",
                tags: &["release".to_owned()],
                source: SOURCE_AGENT,
            })
            .unwrap();
        let b = store
            .add(NewFact {
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "Plot convention",
                content: "use plotly",
                tags: &["quarto".to_owned()],
                source: SOURCE_AGENT,
            })
            .unwrap();
        let _user = store
            .add(NewFact {
                scope: Scope::User,
                project_id: None,
                title: "Prefers Python",
                content: "release scripts in python",
                tags: &["python".to_owned()],
                source: SOURCE_AGENT,
            })
            .unwrap();

        let results = store
            .search("release", None, Some(PROJECT), &[], 10)
            .unwrap();
        assert!(results.iter().any(|fact| fact.id == a.id));
        assert!(results.iter().any(|fact| fact.title == "Prefers Python"));
        assert!(!results.iter().any(|fact| fact.id == b.id));

        let tagged = store
            .search(
                "release",
                Some(Scope::Project),
                Some(PROJECT),
                &["release".to_owned()],
                10,
            )
            .unwrap();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].id, a.id);

        let other = store
            .search(
                "release",
                Some(Scope::Project),
                Some(OTHER_PROJECT),
                &[],
                10,
            )
            .unwrap();
        assert!(other.is_empty());
    }

    #[test]
    fn search_falls_back_to_substring() {
        let (_dir, store) = store();
        let fact = add(
            &store,
            Scope::Project,
            Some(PROJECT),
            "Versioning",
            "bump LOG_FORMAT_VERSION",
        );
        let results = store
            .search(
                "LOG_FORMAT_VERSION",
                Some(Scope::Project),
                Some(PROJECT),
                &[],
                10,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, fact.id);
    }

    #[test]
    fn budget_rejects_over_limit_add_and_update_with_current_facts() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open_with_limits(
            dir.path(),
            MemoryLimits {
                project_chars: 20,
                user_chars: 20,
            },
        )
        .unwrap();
        let fact = add(&store, Scope::Project, Some(PROJECT), "abcd", "efghij");
        let err = store
            .add(NewFact {
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "too much",
                content: "more content",
                tags: &[],
                source: SOURCE_AGENT,
            })
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("20 char budget"), "{message}");
        assert!(
            message.contains(&fact.id),
            "error echoes current facts: {message}"
        );
        assert!(message.contains("abcd: efghij"), "{message}");

        let update_err = store
            .update(
                &fact.id,
                FactPatch {
                    content: Some("12345678901234567890".to_owned()),
                    ..FactPatch::default()
                },
            )
            .unwrap_err();
        assert!(matches!(update_err, MemoryError::OverBudget(_)));
    }

    #[test]
    fn legacy_import_parses_frontmatter_and_is_idempotent() {
        let (dir, store) = store();
        let notes = dir.path().join("memories");
        fs::create_dir_all(&notes).unwrap();
        fs::write(
            notes.join("Release.md"),
            "---\ntags:\n  - git\n  - releases\n---\nBump the version.\n",
        )
        .unwrap();
        fs::write(notes.join("plain.md"), "Just content").unwrap();

        assert_eq!(store.import_legacy(PROJECT, &notes).unwrap(), 2);
        assert_eq!(store.import_legacy(PROJECT, &notes).unwrap(), 0);

        let facts = store.list(Some(Scope::Project), Some(PROJECT)).unwrap();
        assert_eq!(facts.len(), 2);
        let release = facts.iter().find(|fact| fact.title == "Release").unwrap();
        assert_eq!(release.tags, vec!["git", "releases"]);
        assert_eq!(release.content, "Bump the version.");
        assert_eq!(release.source, SOURCE_MIGRATED);
        let plain = facts.iter().find(|fact| fact.title == "plain").unwrap();
        assert_eq!(plain.tags, vec!["plain"]);
        assert_eq!(plain.content, "Just content");
    }

    #[test]
    fn ids_are_unique_slugs() {
        let (_dir, store) = store();
        let mut ids = std::collections::HashSet::new();
        for index in 0..20 {
            let fact = add(&store, Scope::User, None, &format!("t{index}"), "body");
            assert!(ids.insert(fact.id.clone()));
            assert_eq!(fact.id.split('-').count(), 3);
        }
    }

    #[test]
    fn recall_renders_budget_and_drops_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open_with_limits(
            dir.path(),
            MemoryLimits {
                project_chars: 200,
                user_chars: 200,
            },
        )
        .unwrap();
        let _user = add(
            &store,
            Scope::User,
            None,
            "Prefers Python",
            "values pragmatism",
        );
        let _old = add(
            &store,
            Scope::Project,
            Some(PROJECT),
            "Oldest fact",
            "oldoldoldoldoldoldoldold",
        );
        let _new = add(&store, Scope::Project, Some(PROJECT), "Newest fact", "new");
        drop(store);
        let store = MemoryStore::open_with_limits(
            dir.path(),
            MemoryLimits {
                project_chars: 25,
                user_chars: 100,
            },
        )
        .unwrap();
        let block = store.recall(PROJECT).unwrap();
        assert!(block.contains("### User (who you are)"));
        assert!(block.contains("- Prefers Python: values pragmatism"));
        assert!(block.contains("### Project (this codebase)"));
        assert!(block.contains("- Newest fact: new"));
        assert!(block.contains("+1 more (use memory search)"), "{block}");
        assert!(block.contains("project "), "{block}");
        assert!(block.contains("/25 chars"), "{block}");
        assert!(block.contains("Search all facts with `memory search <query>`"));
        insta::assert_snapshot!(block);
    }

    #[test]
    fn recall_empty_store_is_empty() {
        let (_dir, store) = store();
        assert_eq!(store.recall(PROJECT).unwrap(), "");
    }
}
