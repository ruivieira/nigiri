//! `nigiri.git`: typed Git repository operations backed by `nigiri-git` (`gix`).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mlua::{Lua, Result as LuaResult, Table, UserDataRef, Value as LuaValue};
use nigiri_git::{
    AccessPolicy, BranchCreateOptions, BranchDeleteOptions, CheckoutOptions, CloneOptions,
    ConfigScope, DiscoverOptions, FetchOptions, InitOptions, LsRemoteOptions, MergeOptions,
    ObjectFormat, OpenOptions, RemoveWorktreeOptions, ResetMode, RevParseOptions, StatusOptions,
    TagsMode, Transport, UntrackedMode, WorktreeOptions,
};
use nigiri_lua_macro::{lua_class, lua_fn, lua_table};
use tokio::task::spawn_blocking;

use crate::api::fs::make_absolute;
use crate::api::net_addr;
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::plugin_permissions::{Permission, PluginPermissions, PluginReach, require};

const TIMEOUT_ERR: &str = "git operation timed out";

/// The plugin's reach under the current ceiling, as an `AccessPolicy` for
/// `nigiri-git`.
struct GitPolicy {
    reach: PluginReach,
    handle: tokio::runtime::Handle,
}

impl GitPolicy {
    fn new(reach: &PluginReach) -> Self {
        Self {
            reach: reach.clone(),
            handle: tokio::runtime::Handle::current(),
        }
    }
}

impl AccessPolicy for GitPolicy {
    fn allows_host(&self, host: &str, port: u16) -> bool {
        self.reach.egress().allows(host, port)
    }

    fn allows_external_processes(&self) -> bool {
        self.reach.is_allowed(Permission::Run)
    }

    fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        net_addr::resolve_for_git(&self.handle, host, port)
    }
}

/// A policy that permits everything except the checks baked into URL parsing.
struct ProbePolicy;

impl AccessPolicy for ProbePolicy {
    fn allows_host(&self, _host: &str, _port: u16) -> bool {
        true
    }
    fn allows_external_processes(&self) -> bool {
        true
    }
    fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<SocketAddr>, String> {
        Err("not used for classification".to_owned())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    spawn_blocking(work)
        .await
        .map_err(|error| format!("git worker failed: {error}"))?
}

async fn blocking_network<T: Send + 'static>(
    timeout_ms: Option<u64>,
    work: impl FnOnce(Arc<AtomicBool>) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let flag = Arc::new(AtomicBool::new(false));
    let timeout_flag = Arc::clone(&flag);
    let mut join = spawn_blocking(move || work(flag));
    match timeout_ms {
        Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), &mut join).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(format!("git worker failed: {error}")),
            Err(_) => {
                timeout_flag.store(true, Ordering::Release);
                // The worker aborts at its next interrupt check and runs its
                // own cleanup; wait for it so the caller's recovery cannot
                // race a clone that still writes to the destination.
                let _ = join.await;
                Err(format!("{TIMEOUT_ERR} after {ms} ms"))
            }
        },
        None => join
            .await
            .map_err(|error| format!("git worker failed: {error}"))?,
    }
}

fn check_opts(opts: Option<&Table>, allowed: &[&str], context: &str) -> LuaResult<()> {
    if let Some(opts) = opts {
        reject_unknown_fields(opts, allowed, context)?;
    }
    Ok(())
}

fn opt_string_list(opts: Option<&Table>, key: &str, context: &str) -> LuaResult<Vec<String>> {
    let Some(value) = opts.opt::<LuaValue>(key)? else {
        return Ok(Vec::new());
    };
    match value {
        LuaValue::String(s) => Ok(vec![s.to_str()?.to_owned()]),
        LuaValue::Table(t) => {
            let mut out = Vec::new();
            for item in t.sequence_values::<LuaValue>() {
                let item = item?;
                match item {
                    LuaValue::String(s) => out.push(s.to_str()?.to_owned()),
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "{context}: '{key}' entries must be strings, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        other => Err(mlua::Error::runtime(format!(
            "{context}: '{key}' must be a string or an array of strings, got {}",
            other.type_name()
        ))),
    }
}

fn opt_u64(opts: Option<&Table>, key: &str, context: &str) -> LuaResult<Option<u64>> {
    let Some(value) = opts.opt::<i64>(key)? else {
        return Ok(None);
    };
    if value <= 0 {
        return Err(mlua::Error::runtime(format!(
            "{context}: '{key}' must be a positive integer"
        )));
    }
    Ok(Some(value as u64))
}

fn opt_u32(opts: Option<&Table>, key: &str, context: &str) -> LuaResult<Option<u32>> {
    let Some(value) = opts.opt::<i64>(key)? else {
        return Ok(None);
    };
    if value <= 0 || value > i64::from(u32::MAX) {
        return Err(mlua::Error::runtime(format!(
            "{context}: '{key}' must be a positive integer"
        )));
    }
    Ok(Some(value as u32))
}

fn opt_scope(opts: Option<&Table>, context: &str) -> LuaResult<Option<ConfigScope>> {
    let Some(scope) = opts.opt::<String>("scope")? else {
        return Ok(None);
    };
    ConfigScope::parse(&scope)
        .map(Some)
        .map_err(|err| mlua::Error::runtime(format!("{context}: {err}")))
}

fn lua_string_list(lua: &Lua, values: Vec<String>) -> LuaResult<Table> {
    let table = lua.create_table()?;
    for (index, value) in values.into_iter().enumerate() {
        table.set(index + 1, value)?;
    }
    Ok(table)
}

fn lua_oid_map(lua: &Lua, map: &BTreeMap<String, nigiri_git::ObjectId>) -> LuaResult<Table> {
    let table = lua.create_table()?;
    for (key, value) in map {
        table.set(key.as_str(), value.to_string())?;
    }
    Ok(table)
}

fn lua_string_map(lua: &Lua, map: &BTreeMap<String, String>) -> LuaResult<Table> {
    let table = lua.create_table()?;
    for (key, value) in map {
        table.set(key.as_str(), value.as_str())?;
    }
    Ok(table)
}

fn status_opts(lua: &Lua, opts: Option<&Table>) -> LuaResult<(StatusOptions, Option<u32>)> {
    let _ = lua;
    check_opts(opts, &["untracked", "ignored", "paths"], "Repo:status")?;
    let untracked = match opts.opt::<String>("untracked")?.as_deref() {
        None | Some("normal") => UntrackedMode::Normal,
        Some("no") => UntrackedMode::No,
        Some("all") => UntrackedMode::All,
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "Repo:status: untracked must be 'normal', 'no' or 'all', got {other:?}"
            )));
        }
    };
    let ignored = opts.opt_bool("ignored").unwrap_or(false);
    let paths = opt_string_list(opts, "paths", "Repo:status")?;
    Ok((
        StatusOptions {
            untracked,
            ignored,
            paths,
        },
        None,
    ))
}

fn lua_status(lua: &Lua, status: &nigiri_git::Status) -> LuaResult<Table> {
    let table = lua.create_table()?;
    table.set("clean", status.clean)?;
    let entries = lua.create_table()?;
    for (index, entry) in status.entries.iter().enumerate() {
        let row = lua.create_table()?;
        row.set("path", entry.path.as_str())?;
        if let Some(code) = entry.index {
            row.set("index", code.to_string())?;
        }
        if let Some(code) = entry.worktree {
            row.set("worktree", code.to_string())?;
        }
        entries.set(index + 1, row)?;
    }
    table.set("entries", entries)?;
    Ok(table)
}

fn lua_worktree(lua: &Lua, entry: &nigiri_git::WorktreeEntry) -> LuaResult<Table> {
    let row = lua.create_table()?;
    row.set("path", entry.path.to_string_lossy().into_owned())?;
    if let Some(head) = entry.head {
        row.set("head", head.to_string())?;
    }
    if let Some(branch) = &entry.branch {
        row.set("branch", branch.as_str())?;
    }
    row.set("detached", entry.detached)?;
    row.set("bare", entry.bare)?;
    row.set("locked", entry.locked)?;
    if let Some(reason) = &entry.locked_reason {
        row.set("locked_reason", reason.as_str())?;
    }
    if let Some(prunable) = &entry.prunable {
        row.set("prunable", prunable.as_str())?;
    }
    row.set("main", entry.main)?;
    Ok(row)
}

fn lua_remotes(lua: &Lua, remotes: &[nigiri_git::RemoteEntry]) -> LuaResult<Table> {
    let table = lua.create_table()?;
    for (index, remote) in remotes.iter().enumerate() {
        let row = lua.create_table()?;
        row.set("name", remote.name.as_str())?;
        row.set("url", remote.url.as_str())?;
        table.set(index + 1, row)?;
    }
    Ok(table)
}

fn lua_worktrees(lua: &Lua, entries: &[nigiri_git::WorktreeEntry]) -> LuaResult<Table> {
    let table = lua.create_table()?;
    for (index, entry) in entries.iter().enumerate() {
        table.set(index + 1, lua_worktree(lua, entry)?)?;
    }
    Ok(table)
}

fn lua_config_opts(opts: Option<&Table>, context: &str) -> LuaResult<Option<ConfigScope>> {
    check_opts(opts, &["scope"], context)?;
    opt_scope(opts, context)
}

/// The `Repo` userdata.
pub(crate) struct RepoHandle {
    repo: nigiri_git::Repo,
    reach: PluginReach,
}

impl RepoHandle {
    fn perms(&self) -> &PluginPermissions {
        self.reach.permissions()
    }

    fn policy_arc(&self, lua: &Lua) -> Arc<dyn AccessPolicy> {
        Arc::new(GitPolicy::new(&self.reach.now(lua)))
    }
}

fn make_repo(repo: nigiri_git::Repo, reach: PluginReach) -> RepoHandle {
    RepoHandle { repo, reach }
}

fn resolve_path(path: &str) -> Result<PathBuf, String> {
    make_absolute(path)
}

/// Open the repository at `path`. Requires `fs_read`. `opts` is reserved and
/// accepts no fields yet.
///
/// @param path string Repository path.
/// @param opts table? Reserved options table (must be empty).
/// @return (nigiri.git.Repo?, string?) The repository handle, or nil plus an error string.
/// @example
/// local repo, err = nigiri.git.open("/path/to/repo")
/// if not repo then return nil, err end
/// print(repo:root())
#[lua_fn(guard = FsRead)]
async fn open(
    _lua: Lua,
    #[ctx] reach: PluginReach,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<RepoHandle>> {
    check_opts(opts.as_ref(), &[], "nigiri.git.open")?;
    let target = try_pair!(resolve_path(&path));
    let result = try_pair!(
        blocking(move || {
            nigiri_git::open(&target, &OpenOptions::default()).map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(make_repo(result, reach)), None))
}

/// Discover a repository upwards from `path`. Requires `fs_read`.
///
/// @param path string Starting directory.
/// @param opts table? `{ ceiling = string?, across_fs = boolean? }`.
/// @return (nigiri.git.Repo?, string?) The repository handle, or nil plus an error string.
/// @example
/// local repo, err = nigiri.git.discover("/path/to/repo/src")
/// if not repo then return nil, err end
#[lua_fn(guard = FsRead)]
async fn discover(
    _lua: Lua,
    #[ctx] reach: PluginReach,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<RepoHandle>> {
    check_opts(
        opts.as_ref(),
        &["ceiling", "across_fs"],
        "nigiri.git.discover",
    )?;
    let ceiling = match opts.as_ref().opt::<String>("ceiling")? {
        Some(value) => Some(try_pair!(resolve_path(&value))),
        None => None,
    };
    let across_fs = opts.as_ref().opt_bool("across_fs").unwrap_or(false);
    let target = try_pair!(resolve_path(&path));
    let discover_opts = DiscoverOptions {
        ceiling_dirs: ceiling.into_iter().collect(),
        cross_fs: across_fs,
    };
    let result = try_pair!(
        blocking(move || {
            nigiri_git::discover(&target, &discover_opts).map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(make_repo(result, reach)), None))
}

/// Initialize a repository at `path`. Requires `fs_write`.
///
/// @param path string Directory to initialize.
/// @param opts table? `{ bare = boolean?, initial_branch = string?, object_format = "sha1" | "sha256"? }`.
/// @return (nigiri.git.Repo?, string?) The repository handle, or nil plus an error string.
/// @example
/// local repo, err = nigiri.git.init("/tmp/new-repo", { initial_branch = "main" })
/// if not repo then return nil, err end
#[lua_fn(guard = FsWrite)]
async fn init(
    _lua: Lua,
    #[ctx] reach: PluginReach,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<RepoHandle>> {
    check_opts(
        opts.as_ref(),
        &["bare", "initial_branch", "object_format"],
        "nigiri.git.init",
    )?;
    let bare = opts.as_ref().opt_bool("bare").unwrap_or(false);
    let initial_branch = opts.as_ref().opt::<String>("initial_branch")?;
    let object_format = match opts.as_ref().opt::<String>("object_format")? {
        Some(value) => Some(
            ObjectFormat::parse(&value)
                .map_err(|err| mlua::Error::runtime(format!("nigiri.git.init: {err}")))?,
        ),
        None => None,
    };
    let target = try_pair!(resolve_path(&path));
    let init_opts = InitOptions {
        bare,
        initial_branch,
        object_format,
    };
    let result = try_pair!(
        blocking(move || { nigiri_git::init(&target, &init_opts).map_err(|e| e.to_string()) })
            .await
    );
    Ok((Some(make_repo(result, reach)), None))
}

/// Clone `url` into `path`. Requires `fs_write`, plus `net` for HTTPS or
/// `run` for SSH and local transports.
///
/// @param url string Remote URL.
/// @param path string Destination directory (missing or empty).
/// @param opts table? `{ branch = string?, depth = integer?, single_branch = boolean?, no_tags = boolean?, bare = boolean?, remote = string?, timeout_ms = integer? }`.
/// @return (nigiri.git.Repo?, string?) The repository handle, or nil plus an error string.
/// @example
/// local repo, err = nigiri.git.clone("https://github.com/owner/repo.git", "/tmp/repo")
/// if not repo then return nil, err end
#[lua_fn(guard = FsWrite, name = "clone")]
async fn clone_repo(
    lua: Lua,
    #[ctx] reach: PluginReach,
    url: String,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<RepoHandle>> {
    check_opts(
        opts.as_ref(),
        &[
            "branch",
            "depth",
            "single_branch",
            "no_tags",
            "bare",
            "remote",
            "timeout_ms",
        ],
        "nigiri.git.clone",
    )?;
    let branch = opts.as_ref().opt::<String>("branch")?;
    let depth = opt_u32(opts.as_ref(), "depth", "nigiri.git.clone")?;
    let single_branch = opts.as_ref().opt_bool("single_branch").unwrap_or(false);
    let no_tags = opts.as_ref().opt_bool("no_tags").unwrap_or(false);
    let bare = opts.as_ref().opt_bool("bare").unwrap_or(false);
    let remote = opts.as_ref().opt::<String>("remote")?;
    let timeout_ms = opt_u64(opts.as_ref(), "timeout_ms", "nigiri.git.clone")?;
    let target = try_pair!(resolve_path(&path));

    let transport = try_pair!(nigiri_git::classify_url(&url, &ProbePolicy));
    match transport {
        Transport::Https { .. } => require(&lua, reach.permissions(), Permission::Net)?,
        Transport::Ssh | Transport::Local => require(&lua, reach.permissions(), Permission::Run)?,
    }

    let policy: Arc<dyn AccessPolicy> = Arc::new(GitPolicy::new(&reach.now(&lua)));
    let clone_opts = CloneOptions {
        branch,
        depth,
        single_branch,
        no_tags,
        bare,
        remote,
        timeout_ms: None,
    };
    let result = try_pair!(
        blocking_network(timeout_ms, move |flag| {
            nigiri_git::clone_repo_with_interrupt(&url, &target, &clone_opts, policy, &flag)
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(make_repo(result, reach)), None))
}

// ---- Method docs ---------------------------------------------------------

/// Work tree root. Requires `fs_read`. Fails for bare repositories.
///
/// @return (string?, string?) Canonical path, or nil plus an error string.
/// @example
/// local root, err = repo:root()
#[lua_fn]
async fn root(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || {
            repo.root()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(result), None))
}

/// Git directory path. Requires `fs_read`.
///
/// @return (string?, string?) Canonical .git directory path, or nil plus an error string.
/// @example
/// local dir, err = repo:git_dir()
#[lua_fn]
async fn git_dir(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || {
            repo.git_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(result), None))
}

/// Object format (`"sha1"` or `"sha256"`). Requires `fs_read`.
///
/// @return (string?, string?) Object format, or nil plus an error string.
/// @example
/// local fmt = repo:object_format()
#[lua_fn]
async fn object_format(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || repo
            .object_format()
            .map(str::to_owned)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(result), None))
}

/// Resolve and format HEAD. Requires `fs_read`.
///
/// @return (string?, string?) Full hexadecimal OID (40 characters for SHA-1, 64 for SHA-256), or nil plus an error string.
/// @example
/// local head, err = repo:head()
#[lua_fn]
async fn head(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || repo
            .head()
            .map(|id| id.to_string())
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(result), None))
}

/// Short name of the checked-out branch. Requires `fs_read`.
///
/// @return (string?, string?) Branch name; nil with no error for a detached HEAD; nil plus an error on failure.
/// @example
/// local branch, err = repo:current_branch()
#[lua_fn]
async fn current_branch(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    match blocking(move || repo.current_branch().map_err(|e| e.to_string())).await {
        Ok(Some(branch)) => Ok((Some(branch), None)),
        Ok(None) => Ok((None, None)),
        Err(err) => Ok(err_pair(err)),
    }
}

/// Resolve a revision. Requires `fs_read`. Option-like refs raise as argument errors.
///
/// @param spec string Revision specification.
/// @param opts table? `{ verify = boolean?, peel = "commit"?, short = integer? }`.
/// @return (string?, string?) Full OID (or shortened when `short` is given), or nil plus an error string.
/// @example
/// local parent = repo:rev_parse("HEAD^", { peel = "commit" })
#[lua_fn]
async fn rev_parse(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    spec: String,
    opts: Option<Table>,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    check_opts(
        opts.as_ref(),
        &["verify", "peel", "short"],
        "Repo:rev_parse",
    )?;
    if spec.is_empty() || spec.starts_with('-') {
        return Err(mlua::Error::runtime(format!(
            "Repo:rev_parse: revision must not be empty or start with '-': {spec}"
        )));
    }
    match opts.as_ref().opt::<String>("peel")?.as_deref() {
        None | Some("commit") => {}
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "Repo:rev_parse: peel only supports 'commit', got {other:?}"
            )));
        }
    }
    let peel = opts
        .as_ref()
        .opt::<String>("peel")?
        .map(|_| nigiri_git::repo::PelMode::Commit);
    let short = match opts.as_ref().opt::<i64>("short")? {
        Some(width) if (4..=128).contains(&width) => Some(width as u32),
        Some(width) => {
            return Err(mlua::Error::runtime(format!(
                "Repo:rev_parse: short must be between 4 and the OID hex length, got {width}"
            )));
        }
        None => None,
    };
    let rev_opts = RevParseOptions {
        verify: opts.as_ref().opt_bool("verify").unwrap_or(false),
        peel,
        short,
    };
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || { repo.rev_parse(&spec, &rev_opts).map_err(|e| e.to_string()) }).await
    );
    Ok((Some(result), None))
}

/// Resolve an exact full ref to an OID. Requires `fs_read`.
///
/// @param ref string Full reference name.
/// @return (string?, string?) Full hexadecimal OID, or nil plus an error string.
/// @example
/// local sha = repo:ref_oid("refs/heads/main")
#[lua_fn]
async fn ref_oid(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    r#ref: String,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(blocking(move || repo.ref_oid(&r#ref).map_err(|e| e.to_string())).await);
    Ok((Some(result), None))
}

/// Whether an exact ref exists. Requires `fs_read`.
///
/// @param ref string Full reference name.
/// @return (boolean?, string?) True or false, or nil plus an error string.
/// @example
/// local ok = repo:ref_exists("refs/remotes/origin/main")
#[lua_fn]
async fn ref_exists(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    r#ref: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result =
        try_pair!(blocking(move || repo.ref_exists(&r#ref).map_err(|e| e.to_string())).await);
    Ok((Some(result), None))
}

/// Whether a local branch exists. Requires `fs_read`.
///
/// @param name string Short branch name.
/// @return (boolean?, string?) True or false, or nil plus an error string.
/// @example
/// local ok = repo:branch_exists("main")
#[lua_fn]
async fn branch_exists(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result =
        try_pair!(blocking(move || repo.branch_exists(&name).map_err(|e| e.to_string())).await);
    Ok((Some(result), None))
}

/// List branch names. Requires `fs_read`.
///
/// @param opts table? `{ all = boolean? }` to include remote-tracking branches.
/// @return (table?, string?) Array of branch names, or nil plus an error string.
/// @example
/// local names = repo:branches({ all = true })
#[lua_fn]
async fn branches(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    check_opts(opts.as_ref(), &["all"], "Repo:branches")?;
    let all = opts.as_ref().opt_bool("all").unwrap_or(false);
    let repo = this.repo.clone();
    drop(this);
    let names = try_pair!(blocking(move || repo.branches(all).map_err(|e| e.to_string())).await);
    Ok((Some(lua_string_list(&lua, names)?), None))
}

/// Best merge base of two revisions. Requires `fs_read`.
///
/// @param first string First revision.
/// @param second string Second revision.
/// @return (string?, string?) Full OID, or nil plus an error string.
/// @example
/// local base = repo:merge_base("main", "feature")
#[lua_fn]
async fn merge_base(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    first: String,
    second: String,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || repo.merge_base(&first, &second).map_err(|e| e.to_string())).await
    );
    Ok((Some(result), None))
}

/// Whether `ancestor` is reachable from `descendant`. Requires `fs_read`.
///
/// @param ancestor string Ancestor revision.
/// @param descendant string Descendant revision.
/// @return (boolean?, string?) True or false, or nil plus an error string.
/// @example
/// local ok = repo:is_ancestor("HEAD~1", "HEAD")
#[lua_fn]
async fn is_ancestor(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    ancestor: String,
    descendant: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let result = try_pair!(
        blocking(move || {
            repo.is_ancestor(&ancestor, &descendant)
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(result), None))
}

/// Commit counts ahead and behind between two refs. Requires `fs_read`.
///
/// @param local string Local revision.
/// @param remote string Comparison revision.
/// @return (table?, string?) `{ ahead = integer, behind = integer }`, or nil plus an error string.
/// @example
/// local counts = repo:ahead_behind("HEAD", "origin/main")
#[lua_fn]
async fn ahead_behind(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    local: String,
    remote: String,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let counts = try_pair!(
        blocking(move || repo
            .ahead_behind(&local, &remote)
            .map_err(|e| e.to_string()))
        .await
    );
    let table = lua.create_table()?;
    table.set("ahead", counts.ahead)?;
    table.set("behind", counts.behind)?;
    Ok((Some(table), None))
}

/// Structured worktree status. Requires `fs_read`.
///
/// @param opts table? `{ untracked = "normal" | "no" | "all", ignored = boolean?, paths = string | string[]? }`.
/// @return (table?, string?) `{ clean = boolean, entries = { { path = string, index = string?, worktree = string? } } }`, or nil plus an error string.
/// @example
/// local status = repo:status({ untracked = "no" })
#[lua_fn]
async fn status(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let (status_opts, _) = status_opts(&lua, opts.as_ref())?;
    let repo = this.repo.clone();
    drop(this);
    let status =
        try_pair!(blocking(move || repo.status(&status_opts).map_err(|e| e.to_string())).await);
    Ok((Some(lua_status(&lua, &status)?), None))
}

/// Whether the worktree is clean under the given status options. Requires `fs_read`.
///
/// @param opts table? Same fields as `repo:status`.
/// @return (boolean?, string?) True or false, or nil plus an error string.
/// @example
/// local clean = repo:is_clean({ untracked = "no" })
#[lua_fn]
async fn is_clean(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let (status_opts, _) = status_opts(&lua, opts.as_ref())?;
    let repo = this.repo.clone();
    drop(this);
    let clean =
        try_pair!(blocking(move || repo.is_clean(&status_opts).map_err(|e| e.to_string())).await);
    Ok((Some(clean), None))
}

/// Read a configuration value. Requires `fs_read`. A missing key answers nil with no error.
///
/// @param key string Configuration key.
/// @param opts table? `{ scope = "local" | "global" | "system" | "worktree"? }`.
/// @return (string?, string?) Value, or nil plus an error string.
/// @example
/// local branch = repo:config_get("remote.origin.url")
#[lua_fn]
async fn config_get(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    key: String,
    opts: Option<Table>,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let scope = lua_config_opts(opts.as_ref(), "Repo:config_get")?;
    let repo = this.repo.clone();
    drop(this);
    match blocking(move || repo.config_get(&key, scope).map_err(|e| e.to_string())).await {
        Ok(Some(value)) => Ok((Some(value), None)),
        Ok(None) => Ok((None, None)),
        Err(err) => Ok(err_pair(err)),
    }
}

/// Read all values for a configuration key. Requires `fs_read`.
///
/// @param key string Configuration key.
/// @param opts table? `{ scope = "local" | "global" | "system" | "worktree"? }`.
/// @return (table?, string?) Array of values (empty when missing), or nil plus an error string.
/// @example
/// local urls = repo:config_get_all("remote.origin.url")
#[lua_fn]
async fn config_get_all(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    key: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let scope = lua_config_opts(opts.as_ref(), "Repo:config_get_all")?;
    let repo = this.repo.clone();
    drop(this);
    let values = try_pair!(
        blocking(move || repo.config_get_all(&key, scope).map_err(|e| e.to_string())).await
    );
    Ok((Some(lua_string_list(&lua, values)?), None))
}

/// Set a configuration value. Requires `fs_read` and `fs_write`.
///
/// @param key string Configuration key.
/// @param value string New value.
/// @param opts table? `{ scope = "local" | "global" | "system" | "worktree"? }`.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:config_set("core.safecrlf", "false")
#[lua_fn]
async fn config_set(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    key: String,
    value: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    let scope = lua_config_opts(opts.as_ref(), "Repo:config_set")?;
    let repo = this.repo.clone();
    drop(this);
    try_pair!(
        blocking(move || repo
            .config_set(&key, &value, scope)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(true), None))
}

/// List configured remotes. Requires `fs_read`.
///
/// @return (table?, string?) Array of `{ name = string, url = string }`, or nil plus an error string.
/// @example
/// local remotes = repo:remotes()
#[lua_fn]
async fn remotes(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let entries = try_pair!(blocking(move || repo.remotes().map_err(|e| e.to_string())).await);
    Ok((Some(lua_remotes(&lua, &entries)?), None))
}

/// Read a remote's first configured URL. Requires `fs_read`.
///
/// @param name string Remote name.
/// @return (string?, string?) Raw configured URL, `(nil, nil)` when the remote or its URL is not configured, or nil plus an error string.
/// @example
/// local url = repo:remote_url("origin")
#[lua_fn]
async fn remote_url(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    match blocking(move || repo.remote_url(&name).map_err(|e| e.to_string())).await {
        Ok(Some(url)) => Ok((Some(url), None)),
        Ok(None) => Ok((None, None)),
        Err(err) => Ok(err_pair(err)),
    }
}

/// Read a remote's URL after `insteadOf` rewriting. Requires `fs_read`.
///
/// @param name string Remote name.
/// @return (string?, string?) Effective URL, or nil plus an error string.
/// @example
/// local url = repo:remote_get_url("origin")
#[lua_fn]
async fn remote_get_url(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
) -> LuaResult<Pair<String>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    match blocking(move || repo.remote_get_url(&name).map_err(|e| e.to_string())).await {
        Ok(Some(url)) => Ok((Some(url), None)),
        Ok(None) => Ok((None, None)),
        Err(err) => Ok(err_pair(err)),
    }
}

/// Add a remote with a default fetch refspec. Requires `fs_read` and `fs_write`.
///
/// @param name string Remote name.
/// @param url string Remote URL.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:remote_add("origin", "https://github.com/owner/repo.git")
#[lua_fn]
async fn remote_add(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
    url: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    let repo = this.repo.clone();
    drop(this);
    try_pair!(blocking(move || repo.remote_add(&name, &url).map_err(|e| e.to_string())).await);
    Ok((Some(true), None))
}

/// Replace a remote's first URL, keeping remaining URLs. Requires `fs_read` and `fs_write`.
///
/// @param name string Remote name.
/// @param url string New URL.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:remote_set_url("origin", "https://github.com/owner/repo.git")
#[lua_fn]
async fn remote_set_url(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
    url: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    let repo = this.repo.clone();
    drop(this);
    try_pair!(blocking(move || repo.remote_set_url(&name, &url).map_err(|e| e.to_string())).await);
    Ok((Some(true), None))
}

/// Remove a remote and its tracking refs. Requires `fs_read` and `fs_write`.
///
/// @param name string Remote name.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:remote_remove("upstream")
#[lua_fn]
async fn remote_remove(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    let repo = this.repo.clone();
    drop(this);
    try_pair!(blocking(move || repo.remote_remove(&name).map_err(|e| e.to_string())).await);
    Ok((Some(true), None))
}

/// List remote refs and symrefs. Requires `net`.
///
/// @param opts table? `{ remote = string?, refs = string | string[]?, timeout_ms = integer? }`.
/// @return (table?, string?) `{ refs = { [ref] = oid }, symrefs = { [name] = target }, head = oid? }`, or nil plus an error string.
/// @example
/// local result = repo:ls_remote({ refs = { "HEAD" } })
#[lua_fn]
async fn ls_remote(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::Net)?;
    check_opts(
        opts.as_ref(),
        &["remote", "refs", "timeout_ms"],
        "Repo:ls_remote",
    )?;
    let remote = opts.as_ref().opt::<String>("remote")?;
    let refs = opt_string_list(opts.as_ref(), "refs", "Repo:ls_remote")?;
    let timeout_ms = opt_u64(opts.as_ref(), "timeout_ms", "Repo:ls_remote")?;
    let repo = this.repo.clone();
    let policy = this.policy_arc(&lua);
    drop(this);
    let ls_opts = LsRemoteOptions {
        remote,
        refs,
        timeout_ms: None,
    };
    let result = try_pair!(
        blocking_network(timeout_ms, move |flag| {
            repo.ls_remote_with_interrupt(&ls_opts, policy, &flag)
                .map_err(|e| e.to_string())
        })
        .await
    );
    let table = lua.create_table()?;
    table.set("refs", lua_oid_map(&lua, &result.refs)?)?;
    table.set("symrefs", lua_string_map(&lua, &result.symrefs)?)?;
    if let Some(head) = result.head {
        table.set("head", head.to_string())?;
    }
    Ok((Some(table), None))
}

/// Fetch refs from a remote. Requires `net`, `fs_read` and `fs_write`.
///
/// @param opts table? `{ remote = string?, refs = string | string[]?, prune = boolean?, tags = boolean | "all"?, force = boolean?, depth = integer?, timeout_ms = integer? }`.
/// @return (table?, string?) `{ remote = string, refs = { [source] = oid }, updated = { [local] = oid } }`, or nil plus an error string.
/// @example
/// local result = repo:fetch({ remote = "origin", refs = { "refs/pull/42/head" } })
#[lua_fn]
async fn fetch(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::Net)?;
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(
        opts.as_ref(),
        &[
            "remote",
            "refs",
            "prune",
            "tags",
            "force",
            "depth",
            "timeout_ms",
        ],
        "Repo:fetch",
    )?;
    let remote = opts.as_ref().opt::<String>("remote")?;
    let refs = opt_string_list(opts.as_ref(), "refs", "Repo:fetch")?;
    let prune = opts.as_ref().opt_bool("prune").unwrap_or(false);
    let force = opts.as_ref().opt_bool("force").unwrap_or(false);
    let depth = opt_u32(opts.as_ref(), "depth", "Repo:fetch")?;
    let timeout_ms = opt_u64(opts.as_ref(), "timeout_ms", "Repo:fetch")?;
    let tags = match opts.as_ref().opt::<LuaValue>("tags")? {
        None => None,
        Some(LuaValue::Boolean(true)) => Some(TagsMode::True),
        Some(LuaValue::Boolean(false)) => Some(TagsMode::False),
        Some(LuaValue::String(s)) if s.to_str()? == "all" => Some(TagsMode::All),
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "Repo:fetch: tags must be a boolean or 'all', got {}",
                other.type_name()
            )));
        }
    };
    let repo = this.repo.clone();
    let policy = this.policy_arc(&lua);
    drop(this);
    let fetch_opts = FetchOptions {
        remote,
        refs,
        prune,
        tags,
        force,
        depth,
        timeout_ms: None,
    };
    let result = try_pair!(
        blocking_network(timeout_ms, move |flag| {
            repo.fetch_with_interrupt(&fetch_opts, policy, &flag)
                .map_err(|e| e.to_string())
        })
        .await
    );
    let table = lua.create_table()?;
    table.set("remote", result.remote.as_str())?;
    table.set("refs", lua_oid_map(&lua, &result.refs)?)?;
    table.set("updated", lua_oid_map(&lua, &result.updated)?)?;
    Ok((Some(table), None))
}

/// List worktrees, main first. Requires `fs_read`.
///
/// @return (table?, string?) Array of `{ path, head?, branch?, detached, bare, locked, locked_reason?, prunable?, main }`, or nil plus an error string.
/// @example
/// local worktrees = repo:worktrees()
#[lua_fn]
async fn worktrees(lua: Lua, this: UserDataRef<RepoHandle>) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    let repo = this.repo.clone();
    drop(this);
    let entries = try_pair!(blocking(move || repo.worktrees().map_err(|e| e.to_string())).await);
    Ok((Some(lua_worktrees(&lua, &entries)?), None))
}

/// Add a linked worktree. Requires `fs_read` and `fs_write`.
///
/// @param path string Worktree path; parent must exist.
/// @param opts table? `{ ref = string?, branch = string?, detach = boolean?, force = boolean? }`.
/// @return (table?, string?) The new worktree entry, or nil plus an error string.
/// @example
/// local wt = repo:add_worktree("/tmp/wt", { ref = "HEAD", detach = true })
#[lua_fn]
async fn add_worktree(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(
        opts.as_ref(),
        &["ref", "branch", "detach", "force"],
        "Repo:add_worktree",
    )?;
    let wt_opts = WorktreeOptions {
        ref_name: opts.as_ref().opt::<String>("ref")?,
        branch: opts.as_ref().opt::<String>("branch")?,
        detach: opts.as_ref().opt_bool("detach").unwrap_or(false),
        force: opts.as_ref().opt_bool("force").unwrap_or(false),
    };
    let target = try_pair!(resolve_path(&path));
    let repo = this.repo.clone();
    drop(this);
    let entry = try_pair!(
        blocking(move || repo
            .add_worktree(&target, &wt_opts)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(lua_worktree(&lua, &entry)?), None))
}

/// Remove a linked worktree. Requires `fs_read` and `fs_write`. Refuses the main worktree.
///
/// @param path string Linked worktree path.
/// @param opts table? `{ force = boolean? }`.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:remove_worktree("/tmp/wt")
#[lua_fn]
async fn remove_worktree(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(opts.as_ref(), &["force"], "Repo:remove_worktree")?;
    let rm_opts = RemoveWorktreeOptions {
        force: opts.as_ref().opt_bool("force").unwrap_or(false),
    };
    let target = try_pair!(resolve_path(&path));
    let repo = this.repo.clone();
    drop(this);
    try_pair!(
        blocking(move || repo
            .remove_worktree(&target, &rm_opts)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(true), None))
}

/// Check out a ref or branch. Requires `fs_read` and `fs_write`.
///
/// @param ref string Revision to check out.
/// @param opts table? `{ detach = boolean?, branch = string?, track = boolean?, force = boolean? }`.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:checkout("refs/heads/main")
#[lua_fn]
async fn checkout(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    r#ref: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(
        opts.as_ref(),
        &["detach", "branch", "track", "force"],
        "Repo:checkout",
    )?;
    let checkout_opts = CheckoutOptions {
        detach: opts.as_ref().opt_bool("detach").unwrap_or(false),
        branch: opts.as_ref().opt::<String>("branch")?,
        track: opts.as_ref().opt_bool("track").unwrap_or(false),
        force: opts.as_ref().opt_bool("force").unwrap_or(false),
    };
    let repo = this.repo.clone();
    drop(this);
    try_pair!(
        blocking(move || repo
            .checkout(&r#ref, &checkout_opts)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(true), None))
}

/// Reset HEAD and optionally index/worktree. Requires `fs_read` and `fs_write`.
///
/// @param ref string Target revision.
/// @param opts table? `{ mode = "soft" | "mixed" | "hard" | "keep"? }` (default `"mixed"`).
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:reset("HEAD~1", { mode = "hard" })
#[lua_fn]
async fn reset(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    r#ref: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(opts.as_ref(), &["mode"], "Repo:reset")?;
    let mode = match opts.as_ref().opt::<String>("mode")? {
        Some(value) => ResetMode::parse(&value)
            .map_err(|err| mlua::Error::runtime(format!("Repo:reset: {err}")))?,
        None => ResetMode::Mixed,
    };
    let repo = this.repo.clone();
    drop(this);
    try_pair!(blocking(move || repo.reset(&r#ref, mode).map_err(|e| e.to_string())).await);
    Ok((Some(true), None))
}

/// Fast-forward merge. Requires `fs_read` and `fs_write`.
///
/// @param ref string Target revision.
/// @param opts table? `{ ff_only = boolean, no_ff = boolean?, message = string? }`; only `ff_only = true` is supported.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:merge("origin/main", { ff_only = true })
#[lua_fn]
async fn merge(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    r#ref: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(
        opts.as_ref(),
        &["ff_only", "no_ff", "message"],
        "Repo:merge",
    )?;
    let merge_opts = MergeOptions {
        ff_only: opts.as_ref().opt_bool("ff_only").unwrap_or(false),
        no_ff: opts.as_ref().opt_bool("no_ff").unwrap_or(false),
        message: opts.as_ref().opt::<String>("message")?,
    };
    let repo = this.repo.clone();
    drop(this);
    try_pair!(blocking(move || repo.merge(&r#ref, &merge_opts).map_err(|e| e.to_string())).await);
    Ok((Some(true), None))
}

/// Create a local branch. Requires `fs_read` and `fs_write`.
///
/// @param name string New branch name.
/// @param start string? Starting revision (default `"HEAD"`).
/// @param opts table? `{ track = boolean? }`.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:branch_create("feature", "origin/main", { track = true })
#[lua_fn]
async fn branch_create(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
    start: Option<String>,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(opts.as_ref(), &["track"], "Repo:branch_create")?;
    let create_opts = BranchCreateOptions {
        track: opts.as_ref().opt_bool("track").unwrap_or(false),
    };
    let repo = this.repo.clone();
    drop(this);
    try_pair!(
        blocking(move || {
            repo.branch_create(&name, start.as_deref(), &create_opts)
                .map_err(|e| e.to_string())
        })
        .await
    );
    Ok((Some(true), None))
}

/// Delete a local branch. Requires `fs_read` and `fs_write`.
///
/// @param name string Branch name.
/// @param opts table? `{ force = boolean? }`.
/// @return (boolean?, string?) True, or nil plus an error string.
/// @example
/// repo:branch_delete("feature", { force = true })
#[lua_fn]
async fn branch_delete(
    lua: Lua,
    this: UserDataRef<RepoHandle>,
    name: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    require(&lua, this.perms(), Permission::FsRead)?;
    require(&lua, this.perms(), Permission::FsWrite)?;
    check_opts(opts.as_ref(), &["force"], "Repo:branch_delete")?;
    let delete_opts = BranchDeleteOptions {
        force: opts.as_ref().opt_bool("force").unwrap_or(false),
    };
    let repo = this.repo.clone();
    drop(this);
    try_pair!(
        blocking(move || repo
            .branch_delete(&name, &delete_opts)
            .map_err(|e| e.to_string()))
        .await
    );
    Ok((Some(true), None))
}

lua_class! {
    /// A Git repository handle returned by `nigiri.git.open`,
    /// `nigiri.git.discover`, `nigiri.git.init` or `nigiri.git.clone`.
    ///
    /// Every full object ID is hexadecimal and 40 characters long in SHA-1
    /// repositories or 64 in SHA-256 repositories. The repository is reopened on
    /// each call, so on-disk config and worktree changes are observed.
    ///
    /// ```lua
    /// local repo, err = nigiri.git.open("/path/to/repo")
    /// if not repo then return nil, err end
    /// local head, head_err = repo:head()
    /// ```
    "nigiri.git.Repo" => RepoHandle, REPO_DOCS [
        root, git_dir, object_format, head, current_branch, rev_parse,
        ref_oid, ref_exists, branch_exists, branches, merge_base, is_ancestor,
        ahead_behind, status, is_clean, config_get, config_get_all, config_set,
        remotes, remote_url, remote_get_url, remote_add, remote_set_url,
        remote_remove, ls_remote, fetch, worktrees, add_worktree,
        remove_worktree, checkout, reset, merge, branch_create, branch_delete
    ]
}

lua_table! {
    /// Typed Git repository operations backed by pure Rust (`gix`).
    ///
    /// Repository handles are returned by `open`, `discover`, `init` and
    /// `clone`; methods use colon syntax. Runtime failures answer `(nil, err)`.
    /// Network operations reject HTTP and `ext::` transport and disable HTTP
    /// redirects. HTTPS also honours the plugin's `net_hosts` and
    /// `net.allowed_private_hosts` rules. SSH, local transports and credential
    /// helpers require `run`, and their hosts bypass the allowlist and
    /// private-address rules.
    ///
    /// ```lua
    /// local repo, err = nigiri.git.discover("/path/to/repo")
    /// if not repo then return nil, err end
    /// local head, head_err = repo:head()
    /// ```
    "nigiri.git" => pub(crate) fn create_git_table(
        permissions: &PluginPermissions,
        reach: PluginReach,
    ), DOCS [
        open(permissions, reach),
        discover(permissions, reach),
        init(permissions, reach),
        clone_repo(permissions, reach),
    ]
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use mlua::{Lua, Value};
    use test_case::test_case;
    use tokio::task::{LocalSet, spawn_local};

    use super::*;
    use crate::plugin_permissions::{Ceiling, OUTSIDE_CEILING};

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned()
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-m", "first"]);
    }

    fn lua_with_git(perms: PluginPermissions, net_hosts: Option<Vec<String>>) -> Lua {
        let mut perms = perms;
        perms.set_net_hosts(net_hosts.map(|hosts| hosts.into()));
        let lua = Lua::new();
        let reach = PluginReach::new(perms.clone());
        let table = create_git_table(&lua, &perms, reach).unwrap();
        lua.globals().set("git", table).unwrap();
        lua
    }

    #[tokio::test]
    async fn table_registration_and_repo_userdata() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let path = std::fs::canonicalize(&repo_dir).unwrap();
        let path = path.to_str().unwrap();
        let source = format!(
            r#"
assert(type(git.open) == "function")
assert(type(git.discover) == "function")
assert(type(git.init) == "function")
assert(type(git.clone) == "function")
local repo, err = git.open({path:?})
assert(repo, err)
assert(type(repo) == "userdata")
assert(type(repo.head) == "function")
local head, head_err = repo:head()
assert(head, head_err)
assert(#head == 40, "expected 40-char sha1 oid, got " .. #head)
local root = assert(repo:root())
assert(root == {path:?}, root)
local fmt = assert(repo:object_format())
assert(fmt == "sha1", fmt)
local status = assert(repo:status({{ untracked = "no" }}))
assert(status.clean == true)
assert(type(status.entries) == "table")
local branches = assert(repo:branches())
assert(branches[1] == "main")
local wt = assert(repo:worktrees())
assert(#wt == 1 and wt[1].main == true and wt[1].locked == false)
return true
"#
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_fields_and_wrong_types_raise() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let path = repo_dir.to_str().unwrap();
        let err = lua
            .load(format!("git.open({path:?}, {{ bogus = true }})"))
            .exec_async()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        let err = lua.load("git.open({})").exec_async().await.unwrap_err();
        assert!(err.to_string().contains("string"), "{err}");
        let err = lua
            .load(format!(
                "local repo = assert(git.open({path:?})); return repo:status({{ bad = true }})"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        let err = lua
            .load(format!(
                "return assert(git.open({path:?})):rev_parse('--all')"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    #[tokio::test]
    async fn runtime_failures_answer_value_err_pairs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        git(&repo_dir, &["checkout", "-q", "--detach", "HEAD"]);
        let bare_dir = tmp.path().join("bare.git");
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let repo_path = repo_dir.to_str().unwrap();
        let bare_path = bare_dir.to_str().unwrap();
        let missing = tmp.path().join("missing");
        let source = format!(
            r#"
local r, err = git.open({missing:?})
assert(r == nil and err ~= nil and err:find("not found"), tostring(err))

local bare, berr = git.init({bare_path:?}, {{ bare = true }})
assert(bare, berr)
local root, rerr = bare:root()
assert(root == nil and rerr ~= nil and rerr:find("bare"), tostring(rerr))

local repo = assert(git.open({repo_path:?}))
local branch, berr2 = repo:current_branch()
assert(branch == nil and berr2 == nil)

local added, aerr = repo:remote_add("origin", {missing:?})
assert(added, aerr)
local fetched, ferr = repo:fetch()
assert(fetched == nil and ferr ~= nil, "fetch should fail for missing remote")

local merged, merr = repo:merge("HEAD", {{ ff_only = false }})
assert(merged == nil and merr ~= nil and merr:find("ff_only"), tostring(merr))
local bad, baderr = repo:rev_parse("definitely-not-a-ref")
assert(bad == nil and baderr ~= nil)
return true
"#
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn fetch_and_ls_remote_shapes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let bare_dir = tmp.path().join("origin.git");
        git(
            &repo_dir,
            &["clone", "--bare", ".", bare_dir.to_str().unwrap()],
        );
        let work_dir = tmp.path().join("work");
        git(
            &repo_dir,
            &[
                "clone",
                bare_dir.to_str().unwrap(),
                work_dir.to_str().unwrap(),
            ],
        );
        let head = git(&repo_dir, &["rev-parse", "HEAD"]);
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let work_path = work_dir.to_str().unwrap();
        let source = format!(
            r#"
local repo = assert(git.open({work_path:?}))
local ls = assert(repo:ls_remote({{ remote = "origin", refs = {{ "HEAD" }} }}))
assert(ls.symrefs.HEAD == "refs/heads/main", tostring(ls.symrefs.HEAD))
assert(ls.head == {head:?}, tostring(ls.head))
assert(ls.refs["HEAD"] == {head:?} or ls.refs["refs/heads/main"] == {head:?})
local fetched = assert(repo:fetch({{ remote = "origin" }}))
assert(fetched.remote == "origin")
assert(type(fetched.refs) == "table" and type(fetched.updated) == "table")
assert(fetched.updated["refs/remotes/origin/main"] == {head:?})
return true
"#
        );
        lua.load(source).exec_async().await.unwrap();
        assert!(!work_dir.join(".git/FETCH_HEAD").exists());
    }

    #[tokio::test]
    async fn clone_timeout_waits_for_cleanup() {
        const BLOB_BYTES: usize = 48 * 1024 * 1024;
        const TIMEOUT_MS: u64 = 100;
        let tmp = tempfile::tempdir().unwrap();
        let origin_dir = tmp.path().join("origin");
        init_repo(&origin_dir);
        let mut blob = vec![0u8; BLOB_BYTES];
        let mut state = 0x1234_5678_9abc_def0u64;
        for chunk in blob.chunks_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
        }
        std::fs::write(origin_dir.join("big.bin"), &blob).unwrap();
        git(&origin_dir, &["add", "big.bin"]);
        git(&origin_dir, &["commit", "-m", "big"]);

        let dest = tmp.path().join("work");
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let source = format!(
            r#"
local repo, err = git.clone("{}", "{}", {{ timeout_ms = {TIMEOUT_MS} }})
assert(repo == nil, "clone should have timed out")
assert(err and err:find("timed out"), tostring(err))
return true
"#,
            origin_dir.display(),
            dest.display()
        );
        lua.load(source).exec_async().await.unwrap();
        assert!(
            !dest.exists(),
            "a timed-out clone must finish its cleanup before the error is returned"
        );
    }

    #[tokio::test]
    async fn permission_stubs_and_net_hosts() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let repo_path = repo_dir.to_str().unwrap();

        let denied = lua_with_git(PluginPermissions::denied(), None);
        let err = denied
            .load(format!("return git.open({repo_path:?})"))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fs_read"), "{err}");
        let err = denied
            .load(format!(
                "return git.init({:?}, {{}})",
                tmp.path().join("new").to_str().unwrap()
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fs_write"), "{err}");

        let read_only = lua_with_git(PluginPermissions::from_approved(["fs_read"]), None);
        let err = read_only
            .load(format!(
                "local r = assert(git.open({repo_path:?})); return r:config_set('core.x', 'y')"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fs_write"), "{err}");
        let err = read_only
            .load(format!(
                "local r = assert(git.open({repo_path:?})); return r:fetch()"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("net"), "{err}");

        let no_net = lua_with_git(
            PluginPermissions::from_approved(["fs_read", "fs_write"]),
            None,
        );
        let err = no_net
            .load(format!(
                "local r = assert(git.open({repo_path:?})); return r:ls_remote()"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("net"), "{err}");

        let no_run = lua_with_git(PluginPermissions::from_approved(["fs_write"]), None);
        let dest = tmp.path().join("clone-dest");
        let err = no_run
            .load(format!(
                "return git.clone({repo_path:?}, {:?})",
                dest.to_str().unwrap()
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("run"), "{err}");

        let no_net_clone = lua_with_git(PluginPermissions::from_approved(["fs_write"]), None);
        let err = no_net_clone
            .load("return git.clone('https://github.com/owner/repo.git', '/tmp/never')")
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("net"), "{err}");

        git(
            &repo_dir,
            &[
                "config",
                "remote.origin.url",
                "https://github.com/owner/repo.git",
            ],
        );
        let net_hosts = lua_with_git(
            PluginPermissions::from_approved(["fs_read", "net"]),
            Some(vec!["example.com".into()]),
        );
        let source = format!(
            r#"
local repo = assert(git.open({repo_path:?}))
local result, err = repo:ls_remote()
assert(result == nil, "ls_remote should be refused by net_hosts")
assert(err ~= nil and err:lower():find("allowed"), tostring(err))
return true
"#
        );
        net_hosts.load(source).exec_async().await.unwrap();

        let missing = tmp.path().join("missing");
        git(
            &repo_dir,
            &["config", "remote.origin.url", missing.to_str().unwrap()],
        );
        git(
            &repo_dir,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        let no_external = lua_with_git(
            PluginPermissions::from_approved(["fs_read", "fs_write", "net"]),
            None,
        );
        let source = format!(
            r#"
local repo = assert(git.open({repo_path:?}))
local result, err = repo:fetch()
assert(result == nil, "local transport needs run")
assert(err ~= nil and err:lower():find("run") or err:lower():find("permission"), tostring(err))
return true
"#
        );
        no_external.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn ceiling_blocks_git_methods() {
        let owner: Arc<str> = Arc::from("git_ceiling_test");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = Lua::new();
        let reach = PluginReach::new(perms.clone());
        let table = create_git_table(&lua, &perms, reach).unwrap();
        lua.globals().set("git", table).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let path = repo_dir.to_str().unwrap();
        lua.load(format!(
            r#"
local repo = assert(git.open({path:?}))
assert(repo:head())
"#
        ))
        .exec_async()
        .await
        .unwrap();
        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read"]).owned_by(owner),
        ));
        let err = lua
            .load(format!(
                "local repo = assert(git.open({path:?})); return repo:config_set('core.x', 'y')"
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(err.to_string().contains(OUTSIDE_CEILING), "{err}");
    }

    #[tokio::test]
    async fn ceiling_limits_ls_remote_transport() {
        let owner: Arc<str> = Arc::from("git_ceiling_ls_remote");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = Lua::new();
        let reach = PluginReach::new(perms.clone());
        let table = create_git_table(&lua, &perms, reach).unwrap();
        lua.globals().set("git", table).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let bare_dir = tmp.path().join("origin.git");
        git(
            &repo_dir,
            &["clone", "--bare", ".", bare_dir.to_str().unwrap()],
        );
        git(
            &repo_dir,
            &["config", "remote.origin.url", bare_dir.to_str().unwrap()],
        );
        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read", "fs_write", "net"]).owned_by(owner),
        ));
        let path = repo_dir.to_str().unwrap();
        lua.load(format!(
            r#"
local repo = assert(git.open({path:?}))
local result, err = repo:ls_remote()
assert(result == nil, "ls_remote must refuse local transport without run under the ceiling")
assert(err and err:lower():find("run"), tostring(err))
return true
"#
        ))
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn ceiling_limits_clone_transport() {
        assert!(
            std::env::var_os("NEXTEST").is_some(),
            "sets GIT_CONFIG_GLOBAL, run with cargo nextest"
        );
        let owner: Arc<str> = Arc::from("git_ceiling_clone");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = Lua::new();
        let reach = PluginReach::new(perms.clone());
        let table = create_git_table(&lua, &perms, reach).unwrap();
        lua.globals().set("git", table).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let bare_dir = tmp.path().join("origin.git");
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        git(
            &repo_dir,
            &["clone", "--bare", ".", bare_dir.to_str().unwrap()],
        );
        let global = tmp.path().join("gitconfig");
        std::fs::write(
            &global,
            format!(
                "[url \"{}\"]\n\tinsteadOf = https://github.com/owner/repo\n",
                bare_dir.display()
            ),
        )
        .unwrap();
        // SAFETY: Nextest runs each test in its own process, before any thread.
        unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };
        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read", "fs_write", "net"]).owned_by(owner),
        ));
        let dest = tmp.path().join("work");
        lua.load(format!(
            r#"
local repo, err = git.clone("https://github.com/owner/repo", "{}", {{}})
assert(repo == nil, "clone must refuse the insteadOf-rewritten local transport without run under the ceiling")
assert(err and err:lower():find("run"), tostring(err))
return true
"#,
            dest.display()
        ))
        .exec_async()
        .await
        .unwrap();
        assert!(!dest.exists());
    }

    #[test_case("status" ; "status")]
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_calls_yield_on_shared_lua_thread(kind: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
        let lua = lua_with_git(PluginPermissions::trusted(), None);
        let path = repo_dir.to_str().unwrap();
        lua.load(format!(
            r#"
repo = assert(git.open({path:?}))
"#
        ))
        .exec_async()
        .await
        .unwrap();
        let _ = kind;
        let first = lua.load("return repo:head()").eval_async::<MultiValue>();
        let second = lua
            .load("local s = assert(repo:status({ untracked = 'no' })); return s.clean")
            .eval_async::<Value>();
        LocalSet::new()
            .run_until(async {
                let a = spawn_local(first);
                let b = spawn_local(second);
                let (a, b) = tokio::join!(a, b);
                let head = a.unwrap().unwrap().into_iter().next().unwrap();
                assert_eq!(head.as_string().unwrap().to_str().unwrap().len(), 40);
                assert!(b.unwrap().unwrap().as_boolean().unwrap());
            })
            .await;
    }

    use mlua::MultiValue;
}
