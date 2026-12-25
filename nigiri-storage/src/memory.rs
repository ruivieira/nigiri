//! Durable memory facts stored as event-memory views, scoped to the user or a
//! project.
//!
//! One database at `<state_dir>/memory.db`, shared by every frontend and the
//! CLI. All writes go through this module, so budgets and slug ids apply
//! everywhere. Facts are `fact` views in the event-memory SQLite backend,
//! ranked with FTS5 bm25, with a substring fallback for queries FTS5 cannot
//! tokenize, and rendered with the budgeted hot renderer.

use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
use std::time::Duration;

use event_memory::{
    BudgetedRenderer, Config as EventConfig, Error as EventError, Fts5Retrieval, HotScope,
    MemorySystem, NewView, NoConsolidation, ProjectId, Scope as ViewScope, SqliteEventLog, View,
    ViewFilter, ViewHit, ViewId, ViewKind, ViewQuery, ViewSource,
};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::plans::generate_slug;

pub const DEFAULT_PROJECT_CHAR_LIMIT: usize = 2_200;
pub const DEFAULT_USER_CHAR_LIMIT: usize = 1_375;
pub const SOURCE_AGENT: &str = "agent";
pub const SOURCE_REVIEW: &str = "review";
pub const SOURCE_MIGRATED: &str = "migrated";

const DB_FILE: &str = "memory.db";
const DB_LOCK_SUFFIX: &str = ".lock";
const SLUG_RETRIES: usize = 16;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const MAX_TAG_CHARS: usize = 64;
const MAX_SEARCH_LIMIT: usize = 100;
const UNBOUNDED_SEARCH_LIMIT: usize = i64::MAX as usize;
const LEGACY_DIR: &str = "memories";
const PROJECTS_DIR: &str = "projects";
const LEGACY_FACTS_TABLE: &str = "facts";
const LEGACY_FACTS_GUARD_MESSAGE: &str =
    "memory store migrated to event-memory views; upgrade nigiri";
const LEGACY_FACTS_GUARD_TRIGGERS: [(&str, &str); 3] = [
    ("facts_guard_insert", "INSERT"),
    ("facts_guard_update", "UPDATE"),
    ("facts_guard_delete", "DELETE"),
];
const LEGACY_FACT_MIGRATIONS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS legacy_fact_migrations (
  id          TEXT PRIMARY KEY,
  migrated_at TEXT NOT NULL
);
";
const MIGRATIONS_TABLE: &str = "
CREATE TABLE IF NOT EXISTS migrations (
  project_id TEXT PRIMARY KEY,
  done_at    TEXT NOT NULL
);
";
const LEGACY_IMPORT_PENDING_TABLE: &str = "
CREATE TABLE IF NOT EXISTS legacy_import_pending (
  project_id TEXT NOT NULL,
  view_id    TEXT NOT NULL,
  PRIMARY KEY (project_id, view_id)
);
";
const TITLE_BODY_SEPARATOR: &str = ": ";
const LINE_TERMINATOR: &str = "\n";

type StoreSystem = MemorySystem<SqliteEventLog, Fts5Retrieval, NoConsolidation, BudgetedRenderer>;

static LAST_TIMESTAMP_MS: AtomicI64 = AtomicI64::new(0);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryBackend {
    #[default]
    Sqlite,
}

impl MemoryBackend {
    pub const ALL: [MemoryBackend; 1] = [MemoryBackend::Sqlite];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sqlite" => Some(Self::Sqlite),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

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

#[derive(Debug, Clone, Default)]
pub struct MemoryStoreOptions {
    pub db_path: Option<PathBuf>,
    pub limits: MemoryLimits,
    pub backend: MemoryBackend,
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

impl From<EventError> for MemoryError {
    fn from(error: EventError) -> Self {
        match error {
            EventError::Io(error) => Self::Io(error),
            EventError::Sqlite(error) => Self::Sqlite(error),
            EventError::NotFound(message) => Self::NotFound(message),
            other => Self::Invalid(other.to_string()),
        }
    }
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
    system: StoreSystem,
    limits: MemoryLimits,
    state_dir: PathBuf,
    db_path: PathBuf,
}

impl MemoryStore {
    pub fn open(state_dir: impl AsRef<Path>) -> Result<Self, MemoryError> {
        Self::open_with_limits(state_dir, MemoryLimits::default())
    }

    pub fn open_with_limits(
        state_dir: impl AsRef<Path>,
        limits: MemoryLimits,
    ) -> Result<Self, MemoryError> {
        let store = Self::open_raw(
            state_dir,
            MemoryStoreOptions {
                limits,
                ..MemoryStoreOptions::default()
            },
        )?;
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
        Self::open_for_project_with_options(
            state_dir,
            cwd,
            MemoryStoreOptions {
                db_path: db_path.map(Path::to_path_buf),
                limits,
                backend: MemoryBackend::default(),
            },
        )
    }

    /// Like [`Self::open_for_project_with_db`], also selecting the backend.
    pub fn open_for_project_with_options(
        state_dir: impl AsRef<Path>,
        cwd: &Path,
        options: MemoryStoreOptions,
    ) -> Result<Self, MemoryError> {
        let store = Self::open_raw(state_dir, options)?;
        store.migrate_project(cwd)?;
        Ok(store)
    }

    fn open_raw(
        state_dir: impl AsRef<Path>,
        options: MemoryStoreOptions,
    ) -> Result<Self, MemoryError> {
        let state_dir = state_dir.as_ref().to_path_buf();
        let db_path = options.db_path.unwrap_or_else(|| state_dir.join(DB_FILE));
        if let Some(parent) = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let system = open_system(&db_path, options.limits, options.backend)?;
        with_db_lock(&db_path, || migrate_legacy_facts(&db_path, &system))?;
        Ok(Self {
            system,
            limits: options.limits,
            state_dir,
            db_path,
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
        with_db_lock(&self.db_path, || {
            let conn = self.raw_connection()?;
            conn.execute_batch(MIGRATIONS_TABLE)?;
            conn.execute_batch(LEGACY_IMPORT_PENDING_TABLE)?;
            if legacy_import_completed(&conn, project_id)? {
                clear_pending_imports(&conn, project_id)?;
                return Ok(0);
            }
            for id in pending_import_ids(&conn, project_id)? {
                if let Err(error) = self.system.delete_view(&ViewId::new(id.as_str())) {
                    tracing::warn!(%id, error = %error, "memory: failed to remove partially imported legacy fact");
                }
            }
            clear_pending_imports(&conn, project_id)?;
            let mut created: Vec<ViewId> = Vec::new();
            match self.import_legacy_files(project_id, dir, &conn, &mut created) {
                Ok(imported) => {
                    conn.execute(
                        "INSERT OR REPLACE INTO migrations (project_id, done_at) VALUES (?1, ?2)",
                        params![project_id, now_rfc3339()],
                    )?;
                    clear_pending_imports(&conn, project_id)?;
                    Ok(imported)
                }
                Err(error) => {
                    for id in &created {
                        if let Err(cleanup) = self.system.delete_view(id) {
                            tracing::warn!(%id, error = %cleanup, "memory: failed to remove partially imported legacy fact");
                        }
                    }
                    Err(error)
                }
            }
        })
    }

    fn import_legacy_files(
        &self,
        project_id: &str,
        dir: &Path,
        conn: &Connection,
        created: &mut Vec<ViewId>,
    ) -> Result<usize, MemoryError> {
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
            let id = self.unique_id()?;
            conn.execute(
                "INSERT OR IGNORE INTO legacy_import_pending (project_id, view_id) VALUES (?1, ?2)",
                params![project_id, &id],
            )?;
            created.push(ViewId::new(id.as_str()));
            let now = next_timestamp_ms();
            self.system.put_view(fact_new_view(NewFactView {
                id: &id,
                scope: Scope::Project,
                project_id: Some(project_id),
                title: &title,
                content: body.trim(),
                tags,
                source: SOURCE_MIGRATED,
                created_at_ms: now,
                updated_at_ms: now,
            }))?;
            imported += 1;
        }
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
        with_db_lock(&self.db_path, || {
            let existing = self.load_scope_views(fact.scope, project_id)?;
            let used = existing
                .iter()
                .map(|view| fact_chars(&view.title, &view.body))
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
            let id = self.unique_id()?;
            let now = next_timestamp_ms();
            let view = self.system.put_view(fact_new_view(NewFactView {
                id: &id,
                scope: fact.scope,
                project_id,
                title,
                content,
                tags,
                source,
                created_at_ms: now,
                updated_at_ms: now,
            }))?;
            fact_from_view(view)
                .ok_or_else(|| MemoryError::Invalid("stored fact is not a fact view".to_owned()))
        })
    }

    pub fn update(&self, id: &str, patch: FactPatch) -> Result<Fact, MemoryError> {
        with_db_lock(&self.db_path, || {
            let existing_view = self.load_existing_fact(id)?;
            let existing = fact_from_view(existing_view.clone()).ok_or_else(|| {
                MemoryError::Invalid(format!("stored fact {id} is not a fact view"))
            })?;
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
            let scope_views =
                self.load_scope_views(existing.scope, existing.project_id.as_deref())?;
            let used = scope_views
                .iter()
                .filter(|view| view.id.as_str() != existing.id)
                .map(|view| fact_chars(&view.title, &view.body))
                .sum::<usize>();
            let new_chars = fact_chars(&title, &content);
            let limit = self.limits.for_scope(existing.scope);
            if used + new_chars > limit {
                return Err(MemoryError::OverBudget(Box::new(BudgetError::new(
                    existing.scope,
                    used + new_chars,
                    limit,
                    render_fact_list(&scope_views),
                ))));
            }
            let now = next_timestamp_ms();
            let mut updated = NewView::from(existing_view);
            updated.title = title;
            updated.body = content;
            updated.tags = tags;
            updated.source = ViewSource::new(source);
            updated.updated_at_ms = Some(now);
            let view = self.system.put_view(updated)?;
            fact_from_view(view)
                .ok_or_else(|| MemoryError::Invalid(format!("stored fact {id} is not a fact view")))
        })
    }

    pub fn delete(&self, id: &str) -> Result<bool, MemoryError> {
        with_db_lock(&self.db_path, || {
            let view_id = ViewId::new(id);
            let Some(_) = self.load_fact_view(&view_id)? else {
                return Ok(false);
            };
            Ok(self.system.delete_view(&view_id)?)
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Fact>, MemoryError> {
        Ok(self
            .load_fact_view(&ViewId::new(id))?
            .and_then(fact_from_view))
    }

    pub fn list(
        &self,
        scope: Option<Scope>,
        project_id: Option<&str>,
    ) -> Result<Vec<Fact>, MemoryError> {
        let mut views = self.load_visible_views(scope, project_id)?;
        views.sort_by(view_newest_order);
        Ok(views_to_facts(views))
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
        if query.is_empty() {
            let mut views = self.load_visible_views(scope, project_id)?;
            views.retain(|view| tags_match(&view.tags, &want_tags));
            views.sort_by(view_newest_order);
            views.truncate(limit);
            return Ok(views_to_facts(views));
        }

        let mut hits: Vec<ViewHit> = Vec::new();
        for loop_scope in visible_scopes(scope, project_id) {
            let filter = ViewFilter {
                scope: Some(view_scope(loop_scope)),
                project_id: (loop_scope == Scope::Project)
                    .then_some(project_id)
                    .flatten()
                    .map(ProjectId::new),
                kind: Some(ViewKind::FACT),
                include_stale: true,
                ..ViewFilter::default()
            };
            hits.extend(self.system.search_views(&ViewQuery {
                text: query.to_owned(),
                filter,
                limit: Some(UNBOUNDED_SEARCH_LIMIT),
            })?);
        }
        let mut scored: Vec<(f64, View)> = Vec::new();
        for hit in hits {
            let Some(view) = self.system.get_view(&hit.id)? else {
                continue;
            };
            if !is_fact_view(&view) || !tags_match(&view.tags, &want_tags) {
                continue;
            }
            scored.push((hit.score, view));
        }
        scored.sort_by(|(a_score, a_view), (b_score, b_view)| {
            b_score
                .total_cmp(a_score)
                .then_with(|| b_view.updated_at_ms.cmp(&a_view.updated_at_ms))
                .then_with(|| a_view.id.cmp(&b_view.id))
        });
        scored.truncate(limit);
        Ok(views_to_facts(
            scored.into_iter().map(|(_, view)| view).collect(),
        ))
    }

    pub fn recall(&self, project_id: &str) -> Result<String, MemoryError> {
        self.recall_scoped(project_id, RecallScopes::default())
    }

    pub fn recall_scoped(
        &self,
        project_id: &str,
        scopes: RecallScopes,
    ) -> Result<String, MemoryError> {
        let hot = HotScope {
            user: scopes.user,
            project_id: scopes.project.then(|| ProjectId::new(project_id)),
            project: scopes.project,
            kinds: Some(vec![ViewKind::FACT]),
            ..HotScope::default()
        };
        Ok(self.system.render_hot(&hot)?.text)
    }

    fn load_fact_view(&self, id: &ViewId) -> Result<Option<View>, MemoryError> {
        Ok(self.system.get_view(id)?.filter(is_fact_view))
    }

    fn load_existing_fact(&self, id: &str) -> Result<View, MemoryError> {
        self.load_fact_view(&ViewId::new(id))?
            .ok_or_else(|| MemoryError::NotFound(id.to_owned()))
    }

    fn load_visible_views(
        &self,
        scope: Option<Scope>,
        project_id: Option<&str>,
    ) -> Result<Vec<View>, MemoryError> {
        let mut views = Vec::new();
        for scope in scopes_to_load(scope) {
            match project_filter(scope, project_id) {
                Some(pid) => views.extend(self.load_scope_views(scope, Some(pid))?),
                None if scope == Scope::User => views.extend(self.load_scope_views(scope, None)?),
                None => {}
            }
        }
        Ok(views)
    }

    fn load_scope_views(
        &self,
        scope: Scope,
        project_id: Option<&str>,
    ) -> Result<Vec<View>, MemoryError> {
        let filter = ViewFilter {
            scope: Some(view_scope(scope)),
            project_id: project_id.map(ProjectId::new),
            kind: Some(ViewKind::FACT),
            include_stale: true,
            ..ViewFilter::default()
        };
        Ok(self.system.list_views(&filter)?)
    }

    fn unique_id(&self) -> Result<String, MemoryError> {
        for _ in 0..SLUG_RETRIES {
            let id = generate_slug();
            if self.system.get_view(&ViewId::new(id.as_str()))?.is_none() {
                return Ok(id);
            }
        }
        Err(MemoryError::SlugCollision)
    }

    fn raw_connection(&self) -> Result<Connection, MemoryError> {
        open_connection(&self.db_path)
    }
}

fn legacy_import_completed(conn: &Connection, project_id: &str) -> Result<bool, MemoryError> {
    let done = conn
        .query_row(
            "SELECT 1 FROM migrations WHERE project_id = ?1",
            params![project_id],
            |_| Ok(()),
        )
        .optional()?;
    Ok(done.is_some())
}

fn pending_import_ids(conn: &Connection, project_id: &str) -> Result<Vec<String>, MemoryError> {
    let mut stmt = conn.prepare(
        "SELECT view_id FROM legacy_import_pending WHERE project_id = ?1 ORDER BY view_id",
    )?;
    let rows = stmt.query_map(params![project_id], |row| row.get(0))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

fn clear_pending_imports(conn: &Connection, project_id: &str) -> Result<(), MemoryError> {
    conn.execute(
        "DELETE FROM legacy_import_pending WHERE project_id = ?1",
        params![project_id],
    )?;
    Ok(())
}

fn open_connection(db_path: &Path) -> Result<Connection, MemoryError> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    Ok(conn)
}

fn lock_path(db_path: &Path) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(DB_LOCK_SUFFIX);
    PathBuf::from(path)
}

fn with_db_lock<T>(
    db_path: &Path,
    f: impl FnOnce() -> Result<T, MemoryError>,
) -> Result<T, MemoryError> {
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path(db_path))?;
    file.lock()?;
    f()
}

fn open_system(
    db_path: &Path,
    limits: MemoryLimits,
    backend: MemoryBackend,
) -> Result<StoreSystem, MemoryError> {
    match backend {
        MemoryBackend::Sqlite => {
            let config = EventConfig {
                max_search_limit: UNBOUNDED_SEARCH_LIMIT,
                ..EventConfig::default()
            };
            let log = SqliteEventLog::open(db_path, config)?;
            let retrieval = Fts5Retrieval::new(log.clone());
            let renderer = BudgetedRenderer::new(limits.project_chars, limits.user_chars);
            Ok(MemorySystem::new(log, retrieval, NoConsolidation, renderer))
        }
    }
}

struct LegacyFactRow {
    id: String,
    scope: String,
    project_id: Option<String>,
    title: String,
    content: String,
    tags: String,
    source: String,
    created_at: String,
    updated_at: String,
}

fn migrate_legacy_facts(db_path: &Path, system: &StoreSystem) -> Result<(), MemoryError> {
    let Some(rows) = read_legacy_fact_rows(db_path)? else {
        return Ok(());
    };
    let conn = open_connection(db_path)?;
    conn.execute_batch(LEGACY_FACT_MIGRATIONS_TABLE)?;
    install_legacy_facts_guard(&conn)?;
    for row in rows {
        if legacy_fact_migrated(&conn, &row.id)? {
            continue;
        }
        if system.get_view(&ViewId::new(row.id.as_str()))?.is_some() {
            record_legacy_fact_migration(&conn, &row.id)?;
            continue;
        }
        let Some(scope) = Scope::parse(row.scope.trim()) else {
            tracing::warn!(id = %row.id, scope = %row.scope, "memory: skipping legacy fact with unknown scope");
            record_legacy_fact_migration(&conn, &row.id)?;
            continue;
        };
        let project_id = match normalize_project_id(scope, row.project_id.as_deref()) {
            Ok(project_id) => project_id,
            Err(error) => {
                tracing::warn!(id = %row.id, error = %error, "memory: skipping malformed legacy fact row");
                record_legacy_fact_migration(&conn, &row.id)?;
                continue;
            }
        };
        let tags = serde_json::from_str::<Vec<String>>(&row.tags).unwrap_or_default();
        let view = fact_new_view(NewFactView {
            id: &row.id,
            scope,
            project_id,
            title: &row.title,
            content: &row.content,
            tags,
            source: &row.source,
            created_at_ms: rfc3339_to_ms(&row.created_at),
            updated_at_ms: rfc3339_to_ms(&row.updated_at),
        });
        match system.put_view(view) {
            Ok(_) => record_legacy_fact_migration(&conn, &row.id)?,
            Err(EventError::InvalidInput(message)) => {
                tracing::warn!(id = %row.id, error = %message, "memory: skipping malformed legacy fact row");
                record_legacy_fact_migration(&conn, &row.id)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn install_legacy_facts_guard(conn: &Connection) -> Result<(), MemoryError> {
    for (name, event) in LEGACY_FACTS_GUARD_TRIGGERS {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS {name} BEFORE {event} ON {LEGACY_FACTS_TABLE} \
             BEGIN SELECT RAISE(ABORT, '{LEGACY_FACTS_GUARD_MESSAGE}'); END;"
        ))?;
    }
    Ok(())
}

fn legacy_fact_migrated(conn: &Connection, id: &str) -> Result<bool, MemoryError> {
    let migrated = conn
        .query_row(
            "SELECT 1 FROM legacy_fact_migrations WHERE id = ?1",
            params![id],
            |_| Ok(()),
        )
        .optional()?;
    Ok(migrated.is_some())
}

fn record_legacy_fact_migration(conn: &Connection, id: &str) -> Result<(), MemoryError> {
    conn.execute(
        "INSERT OR IGNORE INTO legacy_fact_migrations (id, migrated_at) VALUES (?1, ?2)",
        params![id, now_rfc3339()],
    )?;
    Ok(())
}

fn read_legacy_fact_rows(db_path: &Path) -> Result<Option<Vec<LegacyFactRow>>, MemoryError> {
    if !db_path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [LEGACY_FACTS_TABLE],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(None);
    }
    let mut stmt = conn.prepare(
        "SELECT id, scope, project_id, title, content, tags, source, created_at, updated_at
         FROM facts",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LegacyFactRow {
            id: row.get(0)?,
            scope: row.get(1)?,
            project_id: row.get(2)?,
            title: row.get(3)?,
            content: row.get(4)?,
            tags: row.get(5)?,
            source: row.get(6)?,
            created_at: row.get(7)?,
            updated_at: row.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        match row {
            Ok(row) => out.push(row),
            Err(error) => tracing::warn!(%error, "memory: skipping malformed legacy fact row"),
        }
    }
    Ok(Some(out))
}

struct NewFactView<'a> {
    id: &'a str,
    scope: Scope,
    project_id: Option<&'a str>,
    title: &'a str,
    content: &'a str,
    tags: Vec<String>,
    source: &'a str,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn fact_new_view(fact: NewFactView<'_>) -> NewView {
    let mut view = NewView::new(fact.id, ViewKind::FACT, fact.title)
        .scope(view_scope(fact.scope))
        .body(fact.content)
        .tags(fact.tags)
        .source(fact.source)
        .created_at_ms(fact.created_at_ms)
        .updated_at_ms(fact.updated_at_ms);
    if let Some(project_id) = fact.project_id {
        view = view.project_id(project_id);
    }
    view
}

fn fact_from_view(view: View) -> Option<Fact> {
    if !is_fact_view(&view) {
        return None;
    }
    let scope = match view.scope {
        ViewScope::User => Scope::User,
        ViewScope::Project => Scope::Project,
        ViewScope::Session => return None,
    };
    Some(Fact {
        id: view.id.into_string(),
        scope,
        project_id: view.project_id.map(ProjectId::into_string),
        title: view.title,
        content: view.body,
        tags: view.tags,
        source: view.source.as_str().to_owned(),
        created_at: rfc3339_from_ms(view.created_at_ms),
        updated_at: rfc3339_from_ms(view.updated_at_ms),
        version: i64::try_from(view.version).unwrap_or(i64::MAX),
    })
}

fn views_to_facts(views: Vec<View>) -> Vec<Fact> {
    views.into_iter().filter_map(fact_from_view).collect()
}

fn is_fact_view(view: &View) -> bool {
    view.kind == ViewKind::FACT && matches!(view.scope, ViewScope::User | ViewScope::Project)
}

fn view_newest_order(a: &View, b: &View) -> Ordering {
    b.updated_at_ms
        .cmp(&a.updated_at_ms)
        .then_with(|| b.id.cmp(&a.id))
}

fn view_scope(scope: Scope) -> ViewScope {
    match scope {
        Scope::User => ViewScope::User,
        Scope::Project => ViewScope::Project,
    }
}

fn visible_scopes(scope: Option<Scope>, project_id: Option<&str>) -> Vec<Scope> {
    match scope {
        Some(Scope::User) => vec![Scope::User],
        Some(Scope::Project) => (project_id.is_some())
            .then_some(Scope::Project)
            .into_iter()
            .collect(),
        None => {
            let mut scopes = vec![Scope::User];
            if project_id.is_some() {
                scopes.push(Scope::Project);
            }
            scopes
        }
    }
}

fn next_timestamp_ms() -> i64 {
    let now = Timestamp::now().as_millisecond();
    let mut last = LAST_TIMESTAMP_MS.load(AtomicOrdering::Relaxed);
    loop {
        let next = if now > last { now } else { last + 1 };
        match LAST_TIMESTAMP_MS.compare_exchange_weak(
            last,
            next,
            AtomicOrdering::Relaxed,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

fn now_rfc3339() -> String {
    Timestamp::now().to_string()
}

fn rfc3339_from_ms(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .map_or_else(|_| String::new(), |timestamp| timestamp.to_string())
}

fn rfc3339_to_ms(value: &str) -> i64 {
    value
        .parse::<Timestamp>()
        .map_or(0, |timestamp| timestamp.as_millisecond())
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
    let title = collapse(title);
    let content = collapse(content);
    title.chars().count()
        + TITLE_BODY_SEPARATOR.chars().count()
        + content.chars().count()
        + LINE_TERMINATOR.chars().count()
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_fact_list(views: &[View]) -> String {
    if views.is_empty() {
        return "(none)".to_owned();
    }
    let mut sorted: Vec<&View> = views.iter().collect();
    sorted.sort_by(|a, b| view_newest_order(a, b));
    sorted
        .into_iter()
        .map(|view| format!("- [{}] {}: {}", view.id, view.title, collapse(&view.body)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tags_match(tags: &[String], want: &[String]) -> bool {
    want.is_empty() || want.iter().any(|tag| tags.contains(tag))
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
    use std::fs::TryLockError;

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
    fn db_write_lock_is_exclusive_across_handles() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(DB_FILE);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder_path = db_path.clone();
        let holder = std::thread::spawn(move || {
            with_db_lock(&holder_path, || {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
        });
        locked_rx.recv().unwrap();
        let probe = fs::OpenOptions::new()
            .write(true)
            .open(lock_path(&db_path))
            .unwrap();
        assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
        release_tx.send(()).unwrap();
        holder.join().unwrap().unwrap();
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
    fn search_applies_result_limit_after_tag_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open_with_limits(
            dir.path(),
            MemoryLimits {
                project_chars: 1_000_000,
                user_chars: 1_000,
            },
        )
        .unwrap();
        let tagged = store
            .add(NewFact {
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "release 000",
                content: "body",
                tags: &["tagged".to_owned()],
                source: SOURCE_AGENT,
            })
            .unwrap();
        for index in 1..=100 {
            add(
                &store,
                Scope::Project,
                Some(PROJECT),
                &format!("release {index:03}"),
                "body",
            );
        }
        let results = store
            .search(
                "release",
                Some(Scope::Project),
                Some(PROJECT),
                &["tagged".to_owned()],
                1,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, tagged.id);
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
    fn admitted_facts_fit_the_rendered_line_budget() {
        let tight_dir = tempfile::tempdir().unwrap();
        let tight = MemoryStore::open_with_limits(
            tight_dir.path(),
            MemoryLimits {
                project_chars: 20,
                user_chars: 20,
            },
        )
        .unwrap();
        let err = tight
            .add(NewFact {
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "abcdefgh",
                content: "ijklmnopqrst",
                tags: &[],
                source: SOURCE_AGENT,
            })
            .unwrap_err();
        assert!(matches!(err, MemoryError::OverBudget(_)));

        let roomy_dir = tempfile::tempdir().unwrap();
        let roomy = MemoryStore::open_with_limits(
            roomy_dir.path(),
            MemoryLimits {
                project_chars: 23,
                user_chars: 23,
            },
        )
        .unwrap();
        let fact = add(
            &roomy,
            Scope::Project,
            Some(PROJECT),
            "abcdefgh",
            "ijklmnopqrst",
        );
        let block = roomy.recall(PROJECT).unwrap();
        assert!(block.contains(&format!("- {}: {}", fact.title, fact.content)));
        assert!(!block.contains("more (use memory search)"), "{block}");
    }

    #[test]
    fn legacy_import_recovers_partial_attempt_before_completion() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        fs::write(notes.path().join("Note.md"), "Fresh note").unwrap();
        let store = MemoryStore::open(state.path()).unwrap();
        let conn = store.raw_connection().unwrap();
        conn.execute_batch(MIGRATIONS_TABLE).unwrap();
        conn.execute_batch(LEGACY_IMPORT_PENDING_TABLE).unwrap();
        conn.execute(
            "INSERT INTO legacy_import_pending (project_id, view_id) VALUES (?1, ?2)",
            params![PROJECT, "partial-fact"],
        )
        .unwrap();
        store
            .system
            .put_view(fact_new_view(NewFactView {
                id: "partial-fact",
                scope: Scope::Project,
                project_id: Some(PROJECT),
                title: "Partial",
                content: "stale",
                tags: Vec::new(),
                source: SOURCE_MIGRATED,
                created_at_ms: 1,
                updated_at_ms: 1,
            }))
            .unwrap();
        drop(conn);

        assert_eq!(store.import_legacy(PROJECT, notes.path()).unwrap(), 1);
        assert_eq!(store.import_legacy(PROJECT, notes.path()).unwrap(), 0);
        assert!(store.get("partial-fact").unwrap().is_none());
        let facts = store.list(Some(Scope::Project), Some(PROJECT)).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].title, "Note");

        let conn = store.raw_connection().unwrap();
        let markers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM migrations WHERE project_id = ?1",
                params![PROJECT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(markers, 1);
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM legacy_import_pending WHERE project_id = ?1",
                params![PROJECT],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0);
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
        assert!(!block.contains("Search all facts"), "{block}");
        insta::assert_snapshot!(block);
    }

    #[test]
    fn recall_empty_store_is_empty() {
        let (_dir, store) = store();
        assert_eq!(store.recall(PROJECT).unwrap(), "");
    }

    #[test]
    fn facts_are_stored_as_fact_views_and_leave_no_legacy_table() {
        let (dir, store) = store();
        let fact = add(&store, Scope::Project, Some(PROJECT), "Title", "Body");
        let views = store
            .system
            .list_views(&ViewFilter {
                kind: Some(ViewKind::FACT),
                ..ViewFilter::default()
            })
            .unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].id.as_str(), fact.id);
        assert_eq!(views[0].scope, ViewScope::Project);
        assert_eq!(
            views[0].project_id.as_ref().map(ProjectId::as_str),
            Some(PROJECT)
        );
        assert_eq!(views[0].body, "Body");

        let conn = Connection::open(dir.path().join(DB_FILE)).unwrap();
        let legacy: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'facts'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(legacy.is_none());
    }

    #[test]
    fn backend_defaults_to_sqlite_and_opens_through_options() {
        assert_eq!(MemoryBackend::default(), MemoryBackend::Sqlite);
        assert_eq!(MemoryBackend::Sqlite.as_str(), "sqlite");
        assert_eq!(MemoryBackend::Sqlite.to_string(), "sqlite");
        assert_eq!(MemoryBackend::parse("sqlite"), Some(MemoryBackend::Sqlite));
        assert_eq!(MemoryBackend::parse("other"), None);
        assert_eq!(
            serde_json::to_string(&MemoryBackend::Sqlite).unwrap(),
            "\"sqlite\""
        );
        assert_eq!(
            serde_json::from_str::<MemoryBackend>("\"sqlite\"").unwrap(),
            MemoryBackend::Sqlite
        );
        assert!(serde_json::from_str::<MemoryBackend>("\"other\"").is_err());

        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let store = MemoryStore::open_for_project_with_options(
            state.path(),
            project.path(),
            MemoryStoreOptions {
                backend: MemoryBackend::Sqlite,
                ..MemoryStoreOptions::default()
            },
        )
        .unwrap();
        add(&store, Scope::User, None, "Title", "Body");
        assert_eq!(store.list(Some(Scope::User), None).unwrap().len(), 1);
    }

    #[test]
    fn legacy_facts_table_migrates_to_fact_views_idempotently() {
        const LEGACY_SCHEMA: &str = "CREATE TABLE facts (
            id TEXT PRIMARY KEY,
            scope TEXT NOT NULL CHECK (scope IN ('user', 'project')),
            project_id TEXT,
            title TEXT NOT NULL,
            content TEXT NOT NULL,
            tags TEXT NOT NULL DEFAULT '[]',
            source TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            version INTEGER NOT NULL DEFAULT 1
        );";
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILE);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(LEGACY_SCHEMA).unwrap();
            let rows = [
                (
                    "legacy-project",
                    "project",
                    Some(PROJECT),
                    "Legacy project",
                    "body",
                    r#"["old","tag"]"#,
                    SOURCE_REVIEW,
                    "2024-01-02T03:04:05Z",
                    "2024-02-03T04:05:06Z",
                    7,
                ),
                (
                    "legacy-user",
                    "user",
                    None,
                    "Legacy user",
                    "user body",
                    "[]",
                    SOURCE_AGENT,
                    "2023-01-01T00:00:00Z",
                    "2023-01-01T00:00:00Z",
                    3,
                ),
                (
                    "bad-time",
                    "user",
                    None,
                    "Bad time",
                    "fallback",
                    "[]",
                    SOURCE_AGENT,
                    "not-a-time",
                    "not-a-time",
                    1,
                ),
                (
                    "bad id!",
                    "user",
                    None,
                    "Bad id",
                    "skip",
                    "[]",
                    SOURCE_AGENT,
                    "2024-01-01T00:00:00Z",
                    "2024-01-01T00:00:00Z",
                    1,
                ),
                (
                    "bad-project",
                    "project",
                    None,
                    "Bad project",
                    "skip",
                    "[]",
                    SOURCE_AGENT,
                    "2024-01-01T00:00:00Z",
                    "2024-01-01T00:00:00Z",
                    1,
                ),
                (
                    "",
                    "user",
                    None,
                    "Bad id",
                    "skip",
                    "[]",
                    SOURCE_AGENT,
                    "2024-01-01T00:00:00Z",
                    "2024-01-01T00:00:00Z",
                    1,
                ),
            ];
            for row in rows {
                conn.execute(
                    "INSERT INTO facts (id, scope, project_id, title, content, tags, source, created_at, updated_at, version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9
                    ],
                )
                .unwrap();
            }
        }

        let store = MemoryStore::open(dir.path()).unwrap();
        let facts = store.list(None, Some(PROJECT)).unwrap();
        assert_eq!(facts.len(), 3);
        let project = facts
            .iter()
            .find(|fact| fact.id == "legacy-project")
            .unwrap();
        assert_eq!(project.scope, Scope::Project);
        assert_eq!(project.project_id.as_deref(), Some(PROJECT));
        assert_eq!(project.title, "Legacy project");
        assert_eq!(project.content, "body");
        assert_eq!(project.tags, vec!["old", "tag"]);
        assert_eq!(project.source, SOURCE_REVIEW);
        assert_eq!(
            rfc3339_to_ms(&project.created_at),
            rfc3339_to_ms("2024-01-02T03:04:05Z")
        );
        assert_eq!(
            rfc3339_to_ms(&project.updated_at),
            rfc3339_to_ms("2024-02-03T04:05:06Z")
        );
        assert_eq!(project.version, 1);
        let user = facts.iter().find(|fact| fact.id == "legacy-user").unwrap();
        assert_eq!(user.scope, Scope::User);
        assert_eq!(user.project_id, None);
        assert_eq!(user.version, 1);
        let bad_time = facts.iter().find(|fact| fact.id == "bad-time").unwrap();
        assert_eq!(bad_time.created_at, rfc3339_from_ms(0));
        assert_eq!(bad_time.updated_at, rfc3339_from_ms(0));
        assert!(store.get("bad id!").unwrap().is_none());
        assert!(store.get("bad-project").unwrap().is_none());

        let updated = store
            .update(
                "legacy-project",
                FactPatch {
                    title: Some("Edited".to_owned()),
                    ..FactPatch::default()
                },
            )
            .unwrap();
        assert_eq!(updated.version, 2);
        drop(store);

        let reopened = MemoryStore::open(dir.path()).unwrap();
        let facts = reopened.list(None, Some(PROJECT)).unwrap();
        assert_eq!(facts.len(), 3);
        let project = facts
            .iter()
            .find(|fact| fact.id == "legacy-project")
            .unwrap();
        assert_eq!(project.title, "Edited");
        assert_eq!(project.version, 2);

        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM facts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 6);
        let old_title: String = conn
            .query_row(
                "SELECT title FROM facts WHERE id = 'legacy-project'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_title, "Legacy project");
        let old_version: i64 = conn
            .query_row(
                "SELECT version FROM facts WHERE id = 'legacy-project'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_version, 7);

        for sql in [
            "INSERT INTO facts (id, scope, project_id, title, content, tags, source, created_at, updated_at, version) VALUES ('old-write', 'user', NULL, 'Title', 'Body', '[]', 'agent', '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z', 1)",
            "UPDATE facts SET title = 'changed' WHERE id = 'legacy-user'",
            "DELETE FROM facts WHERE id = 'legacy-user'",
        ] {
            let error = conn.execute(sql, []).unwrap_err().to_string();
            assert!(
                error.contains(LEGACY_FACTS_GUARD_MESSAGE),
                "expected guard error for `{sql}`, got: {error}"
            );
        }

        reopened.delete("legacy-project").unwrap();
        drop(reopened);
        let reopened = MemoryStore::open(dir.path()).unwrap();
        assert!(reopened.get("legacy-project").unwrap().is_none());
        assert_eq!(reopened.list(None, Some(PROJECT)).unwrap().len(), 2);
    }

    #[test]
    fn search_list_get_delete_and_recall_ignore_non_fact_views() {
        let (_dir, store) = store();
        store
            .system
            .put_view(
                NewView::new("summary-user", ViewKind::SUMMARY, "Release summary")
                    .scope(ViewScope::User)
                    .body("release body")
                    .source(ViewSource::AGENT),
            )
            .unwrap();
        store
            .system
            .put_view(
                NewView::new("summary-project", ViewKind::SUMMARY, "Release project")
                    .scope(ViewScope::Project)
                    .project_id(PROJECT)
                    .body("release body")
                    .source(ViewSource::AGENT),
            )
            .unwrap();
        let fact = add(
            &store,
            Scope::Project,
            Some(PROJECT),
            "Real fact",
            "release body",
        );

        let listed = store.list(None, Some(PROJECT)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, fact.id);

        let searched = store
            .search("release", None, Some(PROJECT), &[], 10)
            .unwrap();
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id, fact.id);
        let listed_search = store.search("", None, Some(PROJECT), &[], 10).unwrap();
        assert_eq!(listed_search.len(), 1);
        assert_eq!(listed_search[0].id, fact.id);

        assert!(store.get("summary-user").unwrap().is_none());
        assert!(store.get("summary-project").unwrap().is_none());
        assert!(!store.delete("summary-user").unwrap());
        assert!(!store.delete("summary-project").unwrap());
        assert!(
            store
                .system
                .get_view(&ViewId::new("summary-user"))
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .system
                .get_view(&ViewId::new("summary-project"))
                .unwrap()
                .is_some()
        );

        let block = store.recall(PROJECT).unwrap();
        assert!(block.contains("Real fact"), "{block}");
        assert!(!block.contains("Release summary"), "{block}");
        assert!(!block.contains("Release project"), "{block}");
    }

    #[test]
    fn writes_in_the_same_millisecond_stay_monotonic_newest_first() {
        let first = next_timestamp_ms();
        let second = next_timestamp_ms();
        assert!(second > first);

        let (_dir, store) = store();
        let mut ids = Vec::new();
        for index in 0..20 {
            let fact = add(&store, Scope::User, None, &format!("Title {index}"), "body");
            ids.push(fact.id);
        }
        let facts = store.list(Some(Scope::User), None).unwrap();
        let ordered: Vec<&str> = facts.iter().map(|fact| fact.id.as_str()).collect();
        let expected: Vec<&str> = ids.iter().rev().map(String::as_str).collect();
        assert_eq!(ordered, expected);
        for pair in facts.windows(2) {
            assert!(rfc3339_to_ms(&pair[0].updated_at) > rfc3339_to_ms(&pair[1].updated_at));
        }
    }
}
