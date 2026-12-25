//! `nigiri.memory`: the event-memory-backed durable fact store.
//!
//! Facts are event-memory `fact` views in a SQLite database. Every call opens
//! the configured backend for the active project, applies the configured
//! budgets, and runs the blocking work off the async runtime. Writes go
//! through this API, the memory tool, the review pass, and the CLI, so there
//! is one write funnel.

use std::path::{Path, PathBuf};

use mlua::{Lua, Result as LuaResult, Table};
use nigiri_config::memory_config;
use nigiri_lua_macro::{lua_fn, lua_table};
use nigiri_storage::memory::{
    Fact, FactPatch, MemoryLimits, MemoryStore, MemoryStoreOptions, NewFact, RecallScopes,
    SOURCE_AGENT, Scope,
};
use nigiri_storage::paths;

use crate::api::util::convert::TableExt;
use crate::api::util::pair::Pair;
use crate::plugin_permissions::PluginPermissions;

const DEFAULT_SEARCH_LIMIT: usize = 10;
const SCOPE_KEY: &str = "scope";

fn format_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn resolve_cwd(opts: Option<&Table>) -> LuaResult<PathBuf> {
    if let Some(cwd) = opts.and_then(|opts| opts.opt::<String>("cwd").ok().flatten()) {
        return Ok(PathBuf::from(cwd));
    }
    std::env::current_dir().map_err(|error| mlua::Error::runtime(format!("cwd: {error}")))
}

fn parse_scope(value: Option<&str>) -> Result<Option<Scope>, String> {
    match value {
        None => Ok(None),
        Some(text) => Scope::parse(text)
            .map(Some)
            .ok_or_else(|| format!("unknown memory scope: {text} (expected user or project)")),
    }
}

struct StoreContext {
    store: MemoryStore,
    project_id: String,
}

fn open_store(cwd: &Path) -> Result<StoreContext, String> {
    let config = memory_config();
    let state_dir = paths::state_dir().map_err(format_error)?;
    let limits: MemoryLimits = config.limits();
    let store = MemoryStore::open_for_project_with_options(
        state_dir,
        cwd,
        MemoryStoreOptions {
            db_path: config.path.clone(),
            limits,
            backend: config.backend,
        },
    )
    .map_err(format_error)?;
    Ok(StoreContext {
        store,
        project_id: paths::project_id_for(cwd),
    })
}

fn fact_table(lua: &Lua, fact: &Fact) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    tbl.set("id", fact.id.clone())?;
    tbl.set("scope", fact.scope.as_str())?;
    tbl.set("project_id", fact.project_id.clone())?;
    tbl.set("title", fact.title.clone())?;
    tbl.set("content", fact.content.clone())?;
    let tags = lua.create_table()?;
    for (index, tag) in fact.tags.iter().enumerate() {
        tags.set(index + 1, tag.clone())?;
    }
    tbl.set("tags", tags)?;
    tbl.set("source", fact.source.clone())?;
    tbl.set("created_at", fact.created_at.clone())?;
    tbl.set("updated_at", fact.updated_at.clone())?;
    tbl.set("version", fact.version)?;
    Ok(tbl)
}

fn facts_table(lua: &Lua, facts: &[Fact]) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    for (index, fact) in facts.iter().enumerate() {
        tbl.set(index + 1, fact_table(lua, fact)?)?;
    }
    Ok(tbl)
}

fn string_list(value: Option<Table>) -> LuaResult<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value.sequence_values::<String>().collect()
}

/// Reads the module-level `memory` configuration.
///
/// @return (table) `{enabled, project_enabled, user_enabled, project_char_limit,
///   user_char_limit, backend, path, review = {enabled, interval, max_chars, model}}`.
/// @example
/// local cfg = nigiri.memory.config()
/// if cfg.review.enabled then print(cfg.review.interval) end
#[lua_fn]
fn config(lua: &Lua) -> LuaResult<Table> {
    let cfg = memory_config();
    let tbl = lua.create_table()?;
    tbl.set("enabled", cfg.enabled)?;
    tbl.set("project_enabled", cfg.project_enabled)?;
    tbl.set("user_enabled", cfg.user_enabled)?;
    tbl.set("project_char_limit", cfg.project_char_limit)?;
    tbl.set("user_char_limit", cfg.user_char_limit)?;
    tbl.set("backend", cfg.backend.as_str())?;
    tbl.set(
        "path",
        cfg.path.as_ref().map(|path| path.display().to_string()),
    )?;
    let review = lua.create_table()?;
    review.set("enabled", cfg.review.enabled)?;
    review.set("interval", cfg.review.interval)?;
    review.set("max_chars", cfg.review.max_chars)?;
    review.set("model", cfg.review.model.clone())?;
    tbl.set("review", review)?;
    Ok(tbl)
}

/// Renders the bounded memory block injected into the system prompt. The
/// result is a pure function of the store state, budgets, and enabled scopes.
///
/// @param opts table? Optional `cwd` (string) to pick the project; defaults to
///   the process working directory.
/// @return (string|nil, string|nil) The rendered block, or nil when memory is
///   disabled or empty. An error is returned as the second value.
/// @example
/// local block = nigiri.memory.recall()
#[lua_fn(guard = FsRead)]
async fn recall(_lua: Lua, opts: Option<Table>) -> LuaResult<Pair<String>> {
    let cwd = match resolve_cwd(opts.as_ref()) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let cfg = memory_config();
    if !cfg.enabled {
        return Ok((Some(String::new()), None));
    }
    let scopes = RecallScopes {
        user: cfg.user_enabled,
        project: cfg.project_enabled,
    };
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        ctx.store
            .recall_scoped(&ctx.project_id, scopes)
            .map_err(format_error)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(inner)) => Ok((Some(inner), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

/// Searches facts with FTS5 bm25 ranking, falling back to substring matching.
///
/// @param query string Search terms.
/// @param opts table? Optional fields:
///   `scope` (string?) `"user"` or `"project"`.
///   `tags` (string[]?) only facts carrying any of these tags.
///   `limit` (integer?) maximum results, default 10.
///   `cwd` (string?) project directory, defaults to the process cwd.
/// @return (table|nil, string|nil) Array of fact tables, or nil and an error.
/// @example
/// local facts = nigiri.memory.search("release branch", { tags = { "release" } })
#[lua_fn(guard = FsRead)]
async fn search(lua: Lua, query: String, opts: Option<Table>) -> LuaResult<Pair<Table>> {
    let cwd = match resolve_cwd(opts.as_ref()) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let scope = match opts.as_ref().opt::<String>(SCOPE_KEY)? {
        Some(value) => match parse_scope(Some(&value)) {
            Ok(scope) => scope,
            Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
        },
        None => None,
    };
    let tags = match opts.as_ref().opt::<Table>("tags")? {
        Some(tags) => tags
            .sequence_values::<String>()
            .collect::<LuaResult<Vec<_>>>()?,
        None => Vec::new(),
    };
    let limit = opts
        .as_ref()
        .opt::<usize>("limit")?
        .unwrap_or(DEFAULT_SEARCH_LIMIT);
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        let facts = ctx
            .store
            .search(&query, scope, Some(&ctx.project_id), &tags, limit)
            .map_err(format_error)?;
        Ok::<_, String>(facts)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(facts)) => Ok((Some(facts_table(&lua, &facts)?), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

/// Lists facts for the active project and user scope.
///
/// @param opts table? Optional `scope` (string?) and `cwd` (string?).
/// @return (table|nil, string|nil) Array of fact tables, or nil and an error.
/// @example
/// local facts = nigiri.memory.list({ scope = "project" })
#[lua_fn(guard = FsRead)]
async fn list(lua: Lua, opts: Option<Table>) -> LuaResult<Pair<Table>> {
    let cwd = match resolve_cwd(opts.as_ref()) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let scope = match opts.as_ref().opt::<String>(SCOPE_KEY)? {
        Some(value) => match parse_scope(Some(&value)) {
            Ok(scope) => scope,
            Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
        },
        None => None,
    };
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        let facts = ctx
            .store
            .list(scope, Some(&ctx.project_id))
            .map_err(format_error)?;
        Ok::<_, String>(facts)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(facts)) => Ok((Some(facts_table(&lua, &facts)?), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

/// Adds a durable fact, enforcing the configured character budget.
///
/// @param opts table Required fields: `title` (string), `content` (string).
///   Optional: `tags` (string[]?), `scope` (string?, default `"project"`),
///   `source` (string?, default `"agent"`), `cwd` (string?).
/// @return (table|nil, string|nil) The stored fact, or nil and an error (over
///   budget errors echo the current facts and a consolidate instruction).
/// @example
/// local fact, err = nigiri.memory.add({
///   title = "Release branches",
///   content = "bump LOG_FORMAT_VERSION",
///   tags = { "release" },
/// })
#[lua_fn(guard = [FsRead, FsWrite])]
async fn add(lua: Lua, opts: Table) -> LuaResult<Pair<Table>> {
    let cwd = match resolve_cwd(Some(&opts)) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let title: String = opts.opt("title")?.unwrap_or_default();
    let content: String = opts.opt("content")?.unwrap_or_default();
    let scope = match opts.opt::<String>(SCOPE_KEY)? {
        Some(value) => match parse_scope(Some(&value)) {
            Ok(Some(scope)) => scope,
            Ok(None) => Scope::Project,
            Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
        },
        None => Scope::Project,
    };
    let tags = string_list(opts.opt::<Table>("tags")?)?;
    let source: String = opts
        .opt::<String>("source")?
        .filter(|source| !source.trim().is_empty())
        .unwrap_or_else(|| SOURCE_AGENT.to_owned());
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        let project_id = (scope == Scope::Project).then_some(ctx.project_id.as_str());
        let fact = ctx
            .store
            .add(NewFact {
                scope,
                project_id,
                title: &title,
                content: &content,
                tags: &tags,
                source: &source,
            })
            .map_err(format_error)?;
        Ok::<_, String>(fact)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(fact)) => Ok((Some(fact_table(&lua, &fact)?), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

/// Updates a fact by id, bumping its version and enforcing the budget.
///
/// @param opts table Required `id` (string). Optional `title`, `content`,
///   `tags`, `cwd`.
/// @return (table|nil, string|nil) The updated fact, or nil and an error.
/// @example
/// local fact = nigiri.memory.update({ id = "quiet-harbor", content = "new text" })
#[lua_fn(guard = [FsRead, FsWrite])]
async fn update(lua: Lua, opts: Table) -> LuaResult<Pair<Table>> {
    let cwd = match resolve_cwd(Some(&opts)) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let id: String = opts.opt("id")?.unwrap_or_default();
    if id.trim().is_empty() {
        return Ok(crate::api::util::pair::err_pair("id is required"));
    }
    let patch = FactPatch {
        title: opts.opt("title")?,
        content: opts.opt("content")?,
        tags: match opts.opt::<Table>("tags")? {
            Some(tags) => Some(
                tags.sequence_values::<String>()
                    .collect::<LuaResult<Vec<_>>>()?,
            ),
            None => None,
        },
        source: opts.opt("source")?,
    };
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        ctx.store.update(&id, patch).map_err(format_error)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(fact)) => Ok((Some(fact_table(&lua, &fact)?), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

/// Deletes a fact by id.
///
/// @param id string Fact id.
/// @param opts table? Optional `cwd` (string?).
/// @return (boolean|nil, string|nil) True when a fact was deleted, false when
///   the id was already gone, or nil and an error.
/// @example
/// local deleted, err = nigiri.memory.delete("quiet-harbor")
#[lua_fn(guard = [FsRead, FsWrite])]
async fn delete(_lua: Lua, id: String, opts: Option<Table>) -> LuaResult<Pair<bool>> {
    let cwd = match resolve_cwd(opts.as_ref()) {
        Ok(cwd) => cwd,
        Err(error) => return Ok(crate::api::util::pair::err_pair(error)),
    };
    let result = tokio::task::spawn_blocking(move || {
        let ctx = open_store(&cwd)?;
        ctx.store.delete(&id).map_err(format_error)
    })
    .await
    .map_err(|error| mlua::Error::external(error.to_string()));
    match result {
        Ok(Ok(deleted)) => Ok((Some(deleted), None)),
        Ok(Err(error)) => Ok(crate::api::util::pair::err_pair(error)),
        Err(error) => Err(error),
    }
}

lua_table! {
    /// Durable memory facts stored in SQLite, scoped to the user or the active
    /// project. Every write path shares the configured character budgets.
    ///
    /// `recall` renders the block injected into the system prompt. `search`,
    /// `list`, `add`, `update` and `delete` back the `memory` tool, the
    /// `/memory` picker, the background review pass, and the CLI.
    "nigiri.memory" => pub(crate) fn create_memory_table(perms: &PluginPermissions),
    DOCS [config, recall(perms), search(perms), list(perms), add(perms), update(perms), delete(perms)]
}
