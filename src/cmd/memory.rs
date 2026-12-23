use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail};

use nigiri_storage::StateDir;
use nigiri_storage::memory::{Fact, MemoryLimits, MemoryStore, Scope};
use nigiri_storage::paths;

use crate::cli::{MemoryAction, MemoryScope};

const SEARCH_LIMIT: usize = 20;
const NEEDS_TTY: &str = "refusing to reset memory without a terminal to confirm on, pass --yes";
const CANCELLED: &str = "Cancelled";

pub fn run(action: MemoryAction, storage: &StateDir) -> Result<()> {
    match action {
        MemoryAction::List { project, scope } => {
            let ctx = Opened::open(storage, project.as_deref())?;
            let facts = ctx
                .store
                .list(scope.map(Into::into), Some(&ctx.project_id))?;
            if facts.is_empty() {
                println!("No memories found");
                return Ok(());
            }
            for fact in &facts {
                println!("{}", format_fact(fact));
            }
            Ok(())
        }
        MemoryAction::Show { id } => {
            let store = MemoryStore::open(storage.path())?;
            match store.get(&id)? {
                Some(fact) => print_fact(&fact),
                None => bail!("no memory with id [{id}]"),
            }
            Ok(())
        }
        MemoryAction::Search {
            query,
            project,
            scope,
        } => {
            let ctx = Opened::open(storage, project.as_deref())?;
            let facts = ctx.store.search(
                &query,
                scope.map(Into::into),
                Some(&ctx.project_id),
                &[],
                SEARCH_LIMIT,
            )?;
            if facts.is_empty() {
                println!("No memories found");
                return Ok(());
            }
            for fact in &facts {
                println!("{}", format_fact(fact));
            }
            Ok(())
        }
        MemoryAction::Delete { id } => {
            let store = MemoryStore::open(storage.path())?;
            if store.delete(&id)? {
                println!("Deleted [{id}]");
            } else {
                println!("no memory with id [{id}]");
            }
            Ok(())
        }
        MemoryAction::Reset { scope, yes } => reset(storage, scope, yes),
    }
}

struct Opened {
    store: MemoryStore,
    project_id: String,
}

impl Opened {
    fn open(storage: &StateDir, project: Option<&Path>) -> Result<Self> {
        let cwd = match project {
            Some(path) => paths::normalize_path(path),
            None => env::current_dir().context("read current directory")?,
        };
        if !cwd.exists() {
            bail!("project directory does not exist: {}", cwd.display());
        }
        let store = MemoryStore::open_for_project(storage.path(), &cwd, MemoryLimits::default())?;
        Ok(Self {
            store,
            project_id: paths::project_id_for(&cwd),
        })
    }
}

fn reset(storage: &StateDir, scope: Option<MemoryScope>, yes: bool) -> Result<()> {
    let scope: Scope = scope.unwrap_or(MemoryScope::Project).into();
    let cwd = env::current_dir().context("read current directory")?;
    let store = MemoryStore::open_for_project(storage.path(), &cwd, MemoryLimits::default())?;
    let project_id = paths::project_id_for(&cwd);
    let filter = (scope == Scope::Project).then_some(project_id.as_str());
    let facts = store.list(Some(scope), filter)?;
    if facts.is_empty() {
        println!("No memories found");
        return Ok(());
    }
    if !yes && !confirm(scope, facts.len())? {
        println!("{CANCELLED}");
        return Ok(());
    }
    let mut deleted = 0;
    for fact in &facts {
        if store.delete(&fact.id)? {
            deleted += 1;
        }
    }
    println!("Deleted {deleted} {scope} memories");
    Ok(())
}

fn confirm(scope: Scope, count: usize) -> Result<bool> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        bail!(NEEDS_TTY);
    }
    print!("Delete {count} {scope} memories? [y/N] ");
    io::stdout().flush().context("prompt")?;
    let mut answer = String::new();
    stdin.read_line(&mut answer).context("read answer")?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "YES"))
}

fn format_fact(fact: &Fact) -> String {
    let tags = if fact.tags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", fact.tags.join(", "))
    };
    format!(
        "[{}] ({}) {}: {}{}",
        fact.id,
        fact.scope,
        fact.title,
        collapse(&fact.content),
        tags
    )
}

fn print_fact(fact: &Fact) {
    println!("id: {}", fact.id);
    println!("scope: {}", fact.scope);
    if let Some(project_id) = &fact.project_id {
        println!("project_id: {project_id}");
    }
    println!("title: {}", fact.title);
    println!("tags: {}", fact.tags.join(", "));
    println!("source: {}", fact.source);
    println!("created_at: {}", fact.created_at);
    println!("updated_at: {}", fact.updated_at);
    println!("version: {}", fact.version);
    println!("content:");
    println!("{}", fact.content);
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl From<MemoryScope> for Scope {
    fn from(scope: MemoryScope) -> Self {
        match scope {
            MemoryScope::User => Self::User,
            MemoryScope::Project => Self::Project,
        }
    }
}
