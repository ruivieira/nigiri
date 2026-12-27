use std::collections::{HashMap, VecDeque};
use std::env;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use mlua::{Function, Lua, RegistryKey, Result as LuaResult, Table, Value};
use nigiri_lua_macro::{lua_fn, lua_table};
use nigiri_storage::id::NigiriId;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::sleep;

use crate::api::fs::expand_tilde;
use crate::api::keymap::{InputMode, KeymapWriter};
use crate::api::util::command::{UiAction, ui_roundtrip, ui_send};
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, err_pair, pair, try_pair};
use crate::jobs::{
    CallbackUpdate, CallbackUpdates, JOB_NOT_FOUND_ERR, JobCommand, JobEvent, JobKill, JobOwner,
    JobSnapshot, JobSpec, MAX_TAIL_LINES, Redirect, STDIN_STREAM, deliver_job_event,
};
use crate::plugin_permissions::{Ceiling, Permission, PluginPermissions, require};
use crate::runtime::{active_task_id, job_task_id, strip_traceback, with_jobs};

const DEFAULT_WAIT_MS: u64 = 30_000;

const RUN_OPTIONS: &[&str] = &["cwd", "env", "tail", "timeout_ms", "stdout", "scope"];
const RUN_EMPTY_ARGV_ERR: &str = "run: argv must not be empty";
const RUN_ARGV_TYPE_ERR: &str =
    "run: argv must be a list of strings; shell strings are not accepted";
const NO_TASK_SCOPE_ERR: &str = "no active task; use scope = \"plugin\" or { session = ... }";
const TABLE_SCOPE_ERR: &str = "table scope must be { session = <id> }";
const SCOPE_TYPE_ERR: &str = "scope must be \"task\", \"plugin\", or { session = <id> }";
const JOB_UNWAITABLE_ERR: &str = "jobwait: unknown job id or already waited";
const JOB_WAIT_TIMEOUT_ERR: &str = "jobwait: timed out";
const BLANK_NAME_ERR: &str = "jobstart: name must be non-blank";
const EMPTY_ARGV_ERR: &str = "jobstart: argv table must not be empty";
const CMD_TYPE_ERR: &str = "jobstart: cmd must be a shell string or an argv table";
const STDIN_MODE_ERR: &str = "jobstart: stdin must be \"pipe\" or \"null\"";
const STDIN_PIPE: &str = "pipe";
const STDIN_NULL: &str = "null";
const CHANCLOSE_STREAM_ERR: &str = "chanclose: you can close only \"stdin\"";
const CHANSEND_DATA_ERR: &str = "chansend: data must be a string or a list";

/// Run a command in the background. A string runs through `bash -c` on Unix
/// and through [`agent.shell`](/docs/configuration/#agent) on Windows. A table
/// is spawned as argv with no shell, so nothing in it is read as a redirect, a
/// pipe, or `$(...)`.
/// You get back a job id that you can pass to `jobstop` or `jobwait` to
/// control the process.
///
/// Output nobody has read yet waits in a queue of up to 16 MiB per job.
/// Past that the child blocks on write until `on_stdout` / `on_stderr` or
/// `jobwait` drain it, so a job started where nothing delivers its events,
/// like a tool handler before it returns, pauses there.
///
/// `stdout` and `stderr` route a stream to a file instead of into nigiri. A
/// path is opened for append and handed to the child, so nothing is buffered
/// here: no callback, no tail, no events for that stream, and it counts as
/// truncated everywhere a tail is reported. That makes the two mutually
/// exclusive with `on_stdout` / `on_stderr` for the same stream, and a path
/// additionally needs the `fs_write` permission. To both persist and react,
/// run one job writing the file and a second one tailing it.
///
/// @param cmd string|table Shell command, or an argv table like
///   `{ "tail", "-F", path }`.
/// @param opts table? Optional settings:
///   `cwd` (string?) working directory (tilde is expanded).
///   `env` (table?) extra environment variables, `{ VAR = "value" }`.
///   `on_stdout` (function?) called with `(job_id, line, "stdout", bytes)`
///     for each stdout line, the stream name third as in Neovim (which
///     passes a list of lines where nigiri passes one). `bytes` is the line's
///     length before `max_line_bytes` cut it, so it equals `#line` unless
///     the line was cut. Bytes that are not UTF-8 arrive as U+FFFD.
///   `on_stderr` (function?) called with `(job_id, line, "stderr", bytes)`
///     for each stderr line.
///   `on_exit` (function?) called with `(job_id, code)` when the process finishes.
///   `stdout` (string|false?) append stdout to this path, or `false` to
///     discard it.
///   `stderr` (string|false?) same for stderr; both may name one path.
///   `stdin` (string?) `"pipe"` to write to the job with `chansend`.
///     Defaults to `"null"`, no input. Neovim defaults to `"pipe"`, but a
///     job that reads an open pipe with no data hangs.
///   `scope` (string|table?) job lifetime. `"task"` (default) ends the job
///     with the current call. `"plugin"` keeps it alive until the plugin
///     unloads or reloads. `{ session = "<id>" }` keeps it alive until that
///     session ends, and survives plugin reload.
///   `shared` (boolean?) session jobs only: let other plugins list and stop
///     this job. Defaults to false, which keeps the job private to the
///     plugin that started it. `JobStart` fires for every session job, shared
///     or not; its `data.shared` tells listeners which ones are visible to
///     other plugins.
///   `tail` (integer?) trailing lines per stream kept for `jobinfo` and
///     `jobwait` (default 20, 0 disables, max 1024).
///   `max_line_bytes` (integer?) longest line delivered, in bytes. A longer
///     line is cut at a UTF-8 boundary and ends in `...`, and its rest is
///     skipped without being read into memory. Default, `0`, and max: 64 MiB.
///   `name` (string?) handle for `jobfind`, unique among the live jobs this
///     plugin can see. Starting a second job under a live name is an error.
/// @return (integer?, string?) Job id, or nil plus an error message when the
///   process could not start (binary not found, bad `cwd`, redirect file not
///   writable).
/// @example
/// local id, err = nigiri.fn.jobstart({ "rg", "--json", pattern, dir }, {
///   on_stdout = function(_, line) print(line) end,
///   on_exit = function(_, code) print("exit: " .. code) end,
/// })
/// if not id then
///   nigiri.log.warn("rg failed to start: " .. err)
/// end
#[lua_fn(guard = Run)]
fn jobstart(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    #[ctx] grants: PluginPermissions,
    cmd: Value,
    opts: Option<Table>,
) -> LuaResult<Pair<u32>> {
    let scope = opts
        .as_ref()
        .map(|opts| opts.get::<Value>("scope"))
        .transpose()?
        .unwrap_or(Value::Nil);
    let mut spec = JobSpec::new(
        parse_scope(lua, &plugin, scope, "jobstart")?,
        parse_command(cmd)?,
    );
    let mut tail = None;

    if let Some(ref opts) = opts {
        spec.cwd = opts.opt("cwd").ok().flatten();
        spec.env = opts
            .get::<Table>("env")
            .ok()
            .map(|t| t.pairs::<String, String>().filter_map(Result::ok).collect());
        spec.name = job_name(opts)?;
        spec.on_stdout = callback_key(lua, opts, "on_stdout")?;
        spec.on_stderr = callback_key(lua, opts, "on_stderr")?;
        spec.on_exit = callback_key(lua, opts, "on_exit")?;
        spec.shared = opts.opt_bool("shared").unwrap_or(false);
        spec.pipe_stdin = match opts.opt::<Value>("stdin").ok().flatten() {
            None => false,
            Some(Value::String(mode)) if mode == STDIN_PIPE || mode == STDIN_NULL => {
                mode == STDIN_PIPE
            }
            Some(_) => return Err(mlua::Error::runtime(STDIN_MODE_ERR)),
        };
        spec.ceiling = Ceiling::current_for(lua, &plugin);
        spec.stdout = parse_redirect(
            lua,
            opts,
            "stdout",
            spec.on_stdout.is_some(),
            &grants,
            "jobstart",
        )?;
        spec.stderr = parse_redirect(
            lua,
            opts,
            "stderr",
            spec.on_stderr.is_some(),
            &grants,
            "jobstart",
        )?;
        if let Some(max) = opts.opt_nonzero("max_line_bytes")? {
            spec.max_line_bytes = max;
        }
        tail = opts.opt("tail").ok().flatten();
        if let Some(n) = tail
            && n > MAX_TAIL_LINES
        {
            return Err(mlua::Error::runtime(format!(
                "jobstart: tail must be in 0..={MAX_TAIL_LINES}"
            )));
        }
    }

    let task_id = active_task_id(lua);
    with_jobs(lua, |store| {
        if let Some(ref name) = spec.name
            && let Some(held) = store.find_named(name, task_id, &plugin)
        {
            return Err(mlua::Error::runtime(format!(
                "jobstart: name {name:?} is already held by live job {held}"
            )));
        }
        let id = try_pair!(store.start(spec));
        store.set_tail(id, tail);
        Ok((Some(id), None))
    })
}

fn parse_command(cmd: Value) -> LuaResult<JobCommand> {
    match cmd {
        Value::String(cmd) => Ok(JobCommand::Shell(cmd.to_str()?.to_string())),
        Value::Table(argv) => {
            let argv: Vec<String> = argv.sequence_values().collect::<LuaResult<_>>()?;
            if argv.is_empty() {
                return Err(mlua::Error::runtime(EMPTY_ARGV_ERR));
            }
            Ok(JobCommand::Argv(argv))
        }
        _ => Err(mlua::Error::runtime(CMD_TYPE_ERR)),
    }
}

fn parse_redirect(
    lua: &Lua,
    opts: &Table,
    key: &str,
    has_callback: bool,
    grants: &PluginPermissions,
    context: &str,
) -> LuaResult<Redirect> {
    let Some(value) = opts.opt::<Value>(key)? else {
        return Ok(Redirect::Capture);
    };
    if has_callback {
        return Err(mlua::Error::runtime(format!(
            "{context}: {key} and on_{key} are mutually exclusive; tail the file from a second job to get both"
        )));
    }
    match value {
        Value::Boolean(false) => Ok(Redirect::Discard),
        Value::String(path) => {
            require(lua, grants, Permission::FsWrite)?;
            Ok(Redirect::File(expand_tilde(&path.to_str()?)))
        }
        _ => Err(mlua::Error::runtime(format!(
            "{context}: {key} must be a path string or false"
        ))),
    }
}

fn callback_key(lua: &Lua, opts: &Table, key: &str) -> LuaResult<Option<RegistryKey>> {
    opts.get::<Function>(key)
        .ok()
        .map(|f| lua.create_registry_value(f))
        .transpose()
}

fn job_name(opts: &Table) -> LuaResult<Option<String>> {
    let name = opts.opt::<String>("name")?;
    if name.as_deref().is_some_and(|name| name.trim().is_empty()) {
        return Err(mlua::Error::runtime(BLANK_NAME_ERR));
    }
    Ok(name)
}

/// Find the live job of this plugin that `jobstart` registered under {name}.
/// An exited job never answers, so `jobfind(...) or jobstart(...)` restarts a
/// job that died instead of adopting its id. The name stays on the `joblist`
/// row, which is where you go to see why it died.
///
/// @param name string Name passed to `jobstart`.
/// @return (integer|nil, string|nil) Job id, or nil and an error when no live
///   job holds the name.
/// @example
/// local id = nigiri.fn.jobfind("log-tail")
/// if not id then
///   id = nigiri.fn.jobstart("tail -F /tmp/log", { name = "log-tail", scope = "plugin" })
/// end
#[lua_fn(guard = Run)]
fn jobfind(lua: &Lua, #[ctx] plugin: Arc<str>, name: String) -> LuaResult<Pair<u32>> {
    let task_id = active_task_id(lua);
    let found = with_jobs(lua, |store| store.find_named(&name, task_id, &plugin));
    Ok(pair(found.ok_or(JOB_NOT_FOUND_ERR)))
}

fn parse_scope(lua: &Lua, plugin: &Arc<str>, scope: Value, context: &str) -> LuaResult<JobOwner> {
    let task_scope = || {
        job_task_id(lua)
            .map(JobOwner::Task)
            .ok_or_else(|| mlua::Error::runtime(format!("{context}: {NO_TASK_SCOPE_ERR}")))
    };
    match scope {
        Value::Nil => task_scope(),
        Value::String(name) => match &*name.to_str()? {
            "task" => task_scope(),
            "plugin" => Ok(JobOwner::Plugin(Arc::clone(plugin))),
            other => Err(mlua::Error::runtime(format!(
                "{context}: unknown scope {other:?}; expected \"task\", \"plugin\", or {{ session = ... }}"
            ))),
        },
        Value::Table(scope) => {
            let Value::String(raw) = scope.get::<Value>("session")? else {
                return Err(mlua::Error::runtime(format!(
                    "{context}: {TABLE_SCOPE_ERR}"
                )));
            };
            let session: NigiriId =
                raw.to_str()?
                    .parse()
                    .map_err(|e: nigiri_storage::id::NigiriIdParseError| {
                        mlua::Error::runtime(e.to_string())
                    })?;
            Ok(JobOwner::Session {
                session,
                plugin: Arc::clone(plugin),
            })
        }
        _ => Err(mlua::Error::runtime(format!("{context}: {SCOPE_TYPE_ERR}"))),
    }
}

/// Snapshot a job this plugin can see. Live jobs report tails collected
/// so far; session-owned jobs still answer after they exit.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @return (table|nil, string|nil) `{ id, command, name, pid, session, status,
///   exit_code, elapsed_secs, stdout_lines, stderr_lines }`, or nil and
///   an error. `status` is `"running"` or `"exited"`.
/// @example
/// local info = nigiri.fn.jobinfo(id)
#[lua_fn(guard = Run)]
fn jobinfo(lua: &Lua, #[ctx] plugin: Arc<str>, job_id: u32) -> LuaResult<Pair<Value>> {
    let task_id = active_task_id(lua);
    let snap = with_jobs(lua, |store| store.snapshot(job_id, task_id, &plugin));
    let snap = try_pair!(snap.ok_or(JOB_NOT_FOUND_ERR));
    Ok((Some(Value::Table(snapshot_table(lua, &snap, true)?)), None))
}

/// Attach (or replace) callbacks on a job this plugin can see. This is how a
/// plugin picks its jobs back up after a reload: unloading drops the Lua
/// callbacks of its session-owned jobs, but the processes keep running.
///
/// Keys absent from {opts} leave the current callback alone. Attaching
/// `on_exit` to a job that already exited still fires it once, with the
/// recorded exit code, so a reload racing the exit cannot lose it.
///
/// @param job_id integer Job id, e.g. from `joblist`.
/// @param opts table `on_stdout`, `on_stderr`, `on_exit`: a function, or `false` to clear.
/// @return (boolean|nil, string|nil) true on success, or nil and an error.
/// @example
/// -- A monitor that survives /reload: adopt the live job or start one.
/// local sid = nigiri.session.current()
/// local id = nigiri.fn.jobfind("log-tail")
///   or nigiri.fn.jobstart({ "tail", "-F", path }, {
///     name = "log-tail",
///     scope = { session = sid },
///   })
/// nigiri.fn.jobattach(id, {
///   on_stdout = function(_, line) nigiri.session.notify(line, { session = sid }) end,
///   on_exit = function(_, code) nigiri.session.notify("tail died: " .. code, { session = sid }) end,
/// })
#[lua_fn(guard = Run)]
fn jobattach(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    job_id: u32,
    opts: Table,
) -> LuaResult<Pair<bool>> {
    let updates = CallbackUpdates {
        on_stdout: callback_update(lua, &opts, "on_stdout")?,
        on_stderr: callback_update(lua, &opts, "on_stderr")?,
        on_exit: callback_update(lua, &opts, "on_exit")?,
    };
    let task_id = active_task_id(lua);
    let attached = with_jobs(lua, |store| {
        store.attach(lua, job_id, task_id, &plugin, updates)
    });
    if attached {
        Ok((Some(true), None))
    } else {
        Ok(err_pair(JOB_NOT_FOUND_ERR))
    }
}

fn callback_update(lua: &Lua, opts: &Table, key: &str) -> LuaResult<CallbackUpdate> {
    match opts.get::<Value>(key)? {
        Value::Nil => Ok(CallbackUpdate::Keep),
        Value::Boolean(false) => Ok(CallbackUpdate::Clear),
        Value::Function(callback) => Ok(CallbackUpdate::Set(lua.create_registry_value(callback)?)),
        _ => Err(mlua::Error::runtime(format!(
            "jobattach: {key} must be a function or false"
        ))),
    }
}

/// Write {data} to job {job_id}'s stdin. Start the job with `stdin = "pipe"`.
/// Unlike `vim.fn.chansend`, an error returns nil and a message instead of 0.
/// List items use newline separators. A newline inside an item becomes NUL.
/// The final item has no newline suffix.
///
/// Each call is written whole, so two calls never mix. `chansend` never
/// yields: data the job has not read yet waits in a queue. Once about 16 MiB
/// waits, the queue is full, and `chansend` returns nil and an error and
/// queues nothing. Send it again after the job reads.
///
/// You can call it in a `nigiri.async.on_cancel` hook. Give the job a `plugin`
/// or `session` scope for that, because a task job is killed with its task.
///
/// The job's output still arrives as lines, also when you send raw bytes.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @param data string|integer|table Text to write, a number, or a list of
///   strings and numbers.
/// @return (integer?, string?) Bytes accepted, or nil and an error.
/// @example
/// local id = nigiri.fn.jobstart({ "cat" }, { stdin = "pipe" })
/// nigiri.fn.chansend(id, "hello\n")
/// nigiri.fn.chanclose(id, "stdin")
/// nigiri.fn.jobwait(id)
#[lua_fn(guard = Run)]
fn chansend(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    job_id: u32,
    data: Value,
) -> LuaResult<Pair<usize>> {
    let bytes = match data {
        Value::String(text) => text.as_bytes().to_vec(),
        Value::Integer(number) => number.to_string().into_bytes(),
        Value::Number(number) => number.to_string().into_bytes(),
        Value::Table(lines) => chansend_bytes(&lines)?,
        _ => return Err(mlua::Error::runtime(CHANSEND_DATA_ERR)),
    };
    let task_id = active_task_id(lua);
    Ok(pair(with_jobs(lua, |store| {
        store
            .stdin_writer(job_id, task_id, &plugin)
            .and_then(|stdin| stdin.send(bytes))
    })))
}

fn chansend_bytes(lines: &Table) -> LuaResult<Vec<u8>> {
    let mut bytes = Vec::new();
    for (i, pair) in lines.pairs::<mlua::Integer, Value>().enumerate() {
        let (key, line) = pair.map_err(|_| mlua::Error::runtime(CHANSEND_DATA_ERR))?;
        if key != (i as mlua::Integer + 1) {
            return Err(mlua::Error::runtime(CHANSEND_DATA_ERR));
        }
        if i > 0 {
            bytes.push(b'\n');
        }
        match line {
            Value::String(text) => bytes.extend(
                text.as_bytes()
                    .iter()
                    .map(|&byte| if byte == b'\n' { b'\0' } else { byte }),
            ),
            Value::Integer(number) => bytes.extend(number.to_string().as_bytes()),
            Value::Number(number) => bytes.extend(number.to_string().as_bytes()),
            _ => return Err(mlua::Error::runtime(CHANSEND_DATA_ERR)),
        }
    }
    Ok(bytes)
}

/// Close job {job_id}'s stdin, so the job reads end of file once it has read
/// what `chansend` queued. Like `vim.fn.chanclose`, but only for the
/// `"stdin"` stream: without a stream, Neovim closes every stream, while this
/// closes stdin. The {stream} argument is kept, so a call written for Neovim
/// works unchanged. A later `chansend` answers the no-pipe error.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @param stream string? `"stdin"`, which is also the default. Any other
///   stream throws.
/// @return (integer?, string?) `1`, as Neovim returns, or nil and an error.
/// @example
/// nigiri.fn.chanclose(id, "stdin")
#[lua_fn(guard = Run)]
fn chanclose(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    job_id: u32,
    stream: Value,
) -> LuaResult<Pair<i32>> {
    match stream {
        Value::Nil => {}
        Value::String(stream) if stream == STDIN_STREAM => {}
        _ => return Err(mlua::Error::runtime(CHANCLOSE_STREAM_ERR)),
    }
    let task_id = active_task_id(lua);
    try_pair!(with_jobs(lua, |store| store.close_stdin(job_id, task_id, &plugin)));
    Ok((Some(1), None))
}

/// List jobs this plugin can see, including exited session-owned jobs (so an
/// id started before a reload stays findable). Rows identify the job; call
/// `jobinfo` for tails. Pass a session id to list only that session's jobs:
/// its shared jobs from other plugins come with it, while their private ones
/// stay out. Plugin and task jobs carry no session, so a filter never matches
/// them. Exited jobs stay in the list too, so filter on `status` when only
/// the running ones matter.
///
/// @param session string? Session id filter.
/// @return (table) array of `{ id, command, name, pid, session, status,
///   exit_code, elapsed_secs }`.
/// @example
/// local jobs = nigiri.fn.joblist(nigiri.session.current())
#[lua_fn(guard = Run)]
fn joblist(lua: &Lua, #[ctx] plugin: Arc<str>, session: Option<String>) -> LuaResult<Pair<Value>> {
    let filter = try_pair!(session.map(|raw| raw.parse::<NigiriId>()).transpose());
    let task_id = active_task_id(lua);
    let snaps = with_jobs(lua, |store| store.list(filter, task_id, &plugin));
    let result = lua.create_table()?;
    for (i, snap) in snaps.iter().enumerate() {
        result.set(i + 1, snapshot_table(lua, snap, false)?)?;
    }
    Ok((Some(Value::Table(result)), None))
}

fn snapshot_table(lua: &Lua, snap: &JobSnapshot, tails: bool) -> LuaResult<Table> {
    let row = lua.create_table()?;
    row.set("id", snap.id)?;
    row.set("command", snap.command.as_str())?;
    row.set("name", snap.name.as_deref())?;
    row.set("pid", snap.pid)?;
    row.set("session", snap.session.map(|s| s.to_string()))?;
    row.set("elapsed_secs", snap.elapsed_secs)?;
    row.set(
        "status",
        if snap.exit_code.is_some() {
            "exited"
        } else {
            "running"
        },
    )?;
    row.set("exit_code", snap.exit_code)?;
    if tails {
        row.set(
            "stdout_lines",
            lua.create_sequence_from(snap.stdout_lines.iter().map(String::as_str))?,
        )?;
        row.set(
            "stderr_lines",
            lua.create_sequence_from(snap.stderr_lines.iter().map(String::as_str))?,
        )?;
    }
    Ok(row)
}

/// Kill a running job immediately (SIGKILL on Unix). Safe to call on
/// jobs that already exited or on unknown ids. To stop a session job another
/// plugin started with `shared = true`, name the job's session as well; the
/// call does nothing for any other session. Jobs this plugin started need no
/// session, which is how a job picker stops only the jobs it lists.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @param session string? Session the job must belong to when another plugin started it.
/// @return
/// @example
/// nigiri.fn.jobstop(id)
/// nigiri.fn.jobstop(row.id, session)
#[lua_fn(guard = Run)]
fn jobstop(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    job_id: u32,
    session: Option<String>,
) -> LuaResult<()> {
    let filter = session
        .map(|raw| raw.parse::<NigiriId>())
        .transpose()
        .map_err(|e| mlua::Error::runtime(e.to_string()))?;
    let task_id = active_task_id(lua);
    with_jobs(lua, |store| store.kill(job_id, task_id, &plugin, filter));
    Ok(())
}

/// Drop an exited session-owned job from the store. Running jobs are left
/// alone; use `jobstop` to kill those. Unknown ids are a no-op.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @return
/// @example
/// nigiri.fn.jobforget(id)
#[lua_fn(guard = Run)]
fn jobforget(lua: &Lua, #[ctx] plugin: Arc<str>, job_id: u32) -> LuaResult<()> {
    let task_id = active_task_id(lua);
    with_jobs(lua, |store| store.forget(lua, job_id, task_id, &plugin));
    Ok(())
}

/// Wait for a job to finish and collect its output. Returns a result
/// table with `stdout`, `stderr`, `exit_code`, and `truncated`. The output
/// starts from the job's captured tail, which holds what was delivered before
/// the wait, and a live job adds every line from then on. `truncated` says
/// whether that tail had already lost a line by then (`tail` too small or 0,
/// or the stream redirected away). It doesn't count lines cut by
/// `max_line_bytes`: those still arrive, ending in `...`.
///
/// While waiting, the job's `on_stdout`, `on_stderr`, and `on_exit`
/// callbacks fire as events arrive (like Neovim), so you can stream
/// output into a buffer while parked here. An already-exited
/// session-owned job answers from its snapshot and fires no callbacks.
/// Task and plugin jobs leave the store on exit, so waiting after that
/// answers nil plus an error.
///
/// @param job_id integer Job id returned by `jobstart`.
/// @param timeout_ms integer? Maximum wait in milliseconds (default 30000).
/// @return (table?, string?) `{ stdout, stderr, exit_code, truncated }`, or
///   nil plus an error on timeout or an unknown job.
/// @example
/// local id = nigiri.fn.jobstart("echo hello")
/// local result, err = nigiri.fn.jobwait(id, 5000)
/// if result then
///   print(result.stdout)
/// end
#[lua_fn(guard = Run)]
async fn jobwait(
    lua: Lua,
    #[ctx] plugin: Arc<str>,
    job_id: u32,
    timeout_ms: Option<u64>,
) -> LuaResult<Pair<Table>> {
    let task_id = active_task_id(&lua);
    match wait_for_job(&lua, &plugin, job_id, task_id, timeout_ms, None).await? {
        WaitOutcome::Exited(data) => wait_result(&lua, data),
        WaitOutcome::TimedOut => Ok(err_pair(JOB_WAIT_TIMEOUT_ERR)),
        WaitOutcome::Unknown => Ok(err_pair(JOB_UNWAITABLE_ERR)),
    }
}

/// Run an argv once and wait for it to finish, answering its captured output
/// and exit status. Unlike `jobstart` / `jobwait` this never returns a job id:
/// it spawns the command without a shell, waits up to `timeout_ms`, and kills
/// the process if it overruns. If the calling task is cancelled while parked,
/// the process is still stopped when `timeout_ms` elapses.
///
/// `argv` is required: a non-empty list of strings spawned without a shell, so
/// nothing in it is read as a redirect, a pipe, or `$(...)`. A shell string is
/// rejected.
///
/// The returned table has `ok` (true when `exit_code == 0`), `exit_code`,
/// `stdout`, `stderr`, `truncated` (whether a tail dropped a line or a stream
/// was redirected), and on failure `detail`, the trimmed non-empty stdout and
/// stderr joined by a newline, falling back to `exited <exit_code>` and then
/// `command failed`. Spawn failure and timeout return nil plus an error, and a
/// timed-out process is stopped first.
///
/// @param argv table Non-empty list of strings: the program and its arguments.
/// @param opts table? Optional settings:
///   `cwd` (string?) working directory (tilde is expanded).
///   `env` (table?) extra environment variables, `{ VAR = "value" }`.
///   `tail` (integer?) trailing lines kept per stream (default 1024,
///     0 disables, max 1024).
///   `timeout_ms` (integer?) maximum wait in milliseconds (default 30000).
///   `stdout` (string|false?) append stdout to this path, or `false` to
///     discard it. A path needs the `fs_write` permission. stderr is always
///     captured.
///   `scope` (string|table?) job lifetime: `"task"`, `"plugin"`, or
///     `{ session = "<id>" }`. Defaults to the active task when there is one
///     that owns jobs, otherwise `"plugin"`.
/// @return (table?, string?) `{ ok, exit_code, stdout, stderr, truncated }`
///   plus `detail` on failure, or nil and an error when the process could not
///   start or timed out.
/// @example
/// local result, err = nigiri.fn.run({ "git", "status", "--porcelain" }, {
///   cwd = repo,
///   env = { GIT_TERMINAL_PROMPT = "0" },
///   tail = 1024,
///   timeout_ms = 120000,
/// })
/// if not result then
///   nigiri.log.warn(err)
/// elseif not result.ok then
///   nigiri.log.warn(result.detail)
/// end
#[lua_fn(guard = Run)]
async fn run(
    lua: Lua,
    #[ctx] plugin: Arc<str>,
    #[ctx] grants: PluginPermissions,
    argv: Value,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    let argv = parse_argv(argv)?;
    let binary = argv[0].clone();

    let mut cwd = None;
    let mut env = None;
    let mut tail = MAX_TAIL_LINES;
    let mut timeout_ms = DEFAULT_WAIT_MS;
    let mut stdout = Redirect::Capture;
    let mut scope = Value::Nil;

    if let Some(ref opts) = opts {
        reject_unknown_fields(opts, RUN_OPTIONS, "run")?;
        cwd = opts.opt::<String>("cwd")?;
        env = parse_run_env(opts)?;
        if let Some(value) = opts.opt::<i64>("tail")? {
            if !(0..=MAX_TAIL_LINES as i64).contains(&value) {
                return Err(mlua::Error::runtime(format!(
                    "run: tail must be in 0..={MAX_TAIL_LINES}"
                )));
            }
            tail = value as usize;
        }
        if let Some(value) = opts.opt::<i64>("timeout_ms")? {
            if value < 0 {
                return Err(mlua::Error::runtime(
                    "run: timeout_ms must be a non-negative integer",
                ));
            }
            timeout_ms = value as u64;
        }
        stdout = parse_redirect(&lua, opts, "stdout", false, &grants, "run")?;
        scope = opts.opt::<Value>("scope")?.unwrap_or(Value::Nil);
    }

    let owner = if scope.is_nil() {
        match job_task_id(&lua) {
            Some(id) => JobOwner::Task(id),
            None => JobOwner::Plugin(Arc::clone(&plugin)),
        }
    } else {
        parse_scope(&lua, &plugin, scope, "run")?
    };

    let mut spec = JobSpec::new(owner, JobCommand::Argv(argv));
    spec.cwd = cwd;
    spec.env = env;
    spec.stdout = stdout;
    spec.ceiling = Ceiling::current_for(&lua, &plugin);

    let started = with_jobs(&lua, |store| {
        let id = store.start(spec)?;
        store.set_tail(id, Some(tail));
        let kill = store.kill_handle(id).expect("the job was just started");
        Ok::<(u32, JobKill), String>((id, kill))
    });
    let (job_id, kill) = match started {
        Ok(started) => started,
        Err(reason) => return Ok(err_pair(format!("could not start {binary}: {reason}"))),
    };

    let task_id = active_task_id(&lua);
    let mut timeout = RunTimeout::new(kill, timeout_ms);
    let outcome =
        wait_for_job(&lua, &plugin, job_id, task_id, Some(timeout_ms), Some(tail)).await?;
    timeout.disarm();
    match outcome {
        WaitOutcome::Exited(data) => {
            let ok = data.exit_code == 0;
            let result = lua.create_table()?;
            result.set("ok", ok)?;
            result.set("exit_code", data.exit_code)?;
            result.set("stdout", data.stdout.join("\n"))?;
            result.set("stderr", data.stderr.join("\n"))?;
            result.set("truncated", data.truncated)?;
            if !ok {
                result.set(
                    "detail",
                    failure_detail(&data.stdout, &data.stderr, Some(data.exit_code)),
                )?;
            }
            Ok((Some(result), None))
        }
        WaitOutcome::TimedOut => {
            with_jobs(&lua, |store| store.kill(job_id, task_id, &plugin, None));
            Ok(err_pair(format!(
                "{binary} did not finish: {JOB_WAIT_TIMEOUT_ERR}"
            )))
        }
        WaitOutcome::Unknown => Ok(err_pair(format!(
            "{binary} did not finish: {JOB_UNWAITABLE_ERR}"
        ))),
    }
}

fn parse_argv(cmd: Value) -> LuaResult<Vec<String>> {
    match cmd {
        Value::Table(argv) => {
            let argv: Vec<String> = argv
                .sequence_values::<Value>()
                .map(|item| match item? {
                    Value::String(text) => Ok(text.to_str()?.to_string()),
                    other => Err(mlua::Error::runtime(format!(
                        "run: argv items must be strings, got {}",
                        other.type_name()
                    ))),
                })
                .collect::<LuaResult<_>>()?;
            if argv.is_empty() {
                return Err(mlua::Error::runtime(RUN_EMPTY_ARGV_ERR));
            }
            Ok(argv)
        }
        _ => Err(mlua::Error::runtime(RUN_ARGV_TYPE_ERR)),
    }
}

fn parse_run_env(opts: &Table) -> LuaResult<Option<HashMap<String, String>>> {
    match opts.opt::<Value>("env")? {
        None => Ok(None),
        Some(Value::Table(table)) => {
            let mut env = HashMap::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                let Value::String(key) = key else {
                    return Err(mlua::Error::runtime("run: env keys must be strings"));
                };
                let Value::String(value) = value else {
                    return Err(mlua::Error::runtime(format!(
                        "run: env value for {:?} must be a string",
                        key.to_str()?
                    )));
                };
                env.insert(key.to_str()?.to_string(), value.to_str()?.to_string());
            }
            Ok(Some(env))
        }
        Some(_) => Err(mlua::Error::runtime(
            "run: env must be a table of string values",
        )),
    }
}

/// Stops a `run` job at its deadline even when cancellation drops the wait.
/// Its `Drop` holds no `Lua` and makes no VM call, since a GC sweep can drop
/// the enclosing coroutine.
pub(crate) struct RunTimeout {
    kill: Option<JobKill>,
    deadline: tokio::time::Instant,
}

impl RunTimeout {
    pub(crate) fn new(kill: JobKill, timeout_ms: u64) -> Self {
        Self {
            kill: Some(kill),
            deadline: tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
        }
    }

    /// The wait finished on its own: the deadline no longer needs to fire.
    pub(crate) fn disarm(&mut self) {
        self.kill = None;
    }
}

impl Drop for RunTimeout {
    fn drop(&mut self) {
        let Some(kill) = self.kill.take() else {
            return;
        };
        let deadline = self.deadline;
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    kill.kill();
                });
            }
            Err(_) => kill.kill(),
        }
    }
}

/// What one wait collected from a job that finished.
struct WaitData {
    stdout: Vec<String>,
    stderr: Vec<String>,
    exit_code: i32,
    truncated: bool,
}

enum WaitOutcome {
    Exited(WaitData),
    TimedOut,
    Unknown,
}

/// Lines a wait collects. `jobwait` keeps every live line; `run` bounds each
/// stream to its `tail` and accounts for lines dropped here.
struct OutputCollector {
    stdout: VecDeque<String>,
    stderr: VecDeque<String>,
    tail: Option<usize>,
    truncated: bool,
}

impl OutputCollector {
    fn new(snap: &JobSnapshot, tail: Option<usize>) -> Self {
        let mut collector = Self {
            stdout: VecDeque::new(),
            stderr: VecDeque::new(),
            tail,
            truncated: snap.dropped_output,
        };
        for line in &snap.stdout_lines {
            collector.push(true, line.clone());
        }
        for line in &snap.stderr_lines {
            collector.push(false, line.clone());
        }
        collector
    }

    fn push(&mut self, stdout: bool, line: String) {
        if let Some(cap) = self.tail {
            if cap == 0 {
                self.truncated = true;
                return;
            }
            let lines = if stdout {
                &mut self.stdout
            } else {
                &mut self.stderr
            };
            if lines.len() >= cap {
                lines.pop_front();
                self.truncated = true;
            }
            lines.push_back(line);
        } else {
            let lines = if stdout {
                &mut self.stdout
            } else {
                &mut self.stderr
            };
            lines.push_back(line);
        }
    }

    fn into_wait_data(self, exit_code: i32) -> WaitData {
        WaitData {
            stdout: self.stdout.into_iter().collect(),
            stderr: self.stderr.into_iter().collect(),
            exit_code,
            truncated: self.truncated,
        }
    }
}

/// The wait loop `jobwait` and `run` share: deliver events (so callbacks and
/// job completion run), collect stdout/stderr, and report the exit code.
async fn wait_for_job(
    lua: &Lua,
    plugin: &Arc<str>,
    job_id: u32,
    task_id: Option<u64>,
    timeout_ms: Option<u64>,
    tail: Option<usize>,
) -> LuaResult<WaitOutcome> {
    let Some(snap) = with_jobs(lua, |store| store.snapshot(job_id, task_id, plugin)) else {
        return Ok(WaitOutcome::Unknown);
    };
    let mut collector = OutputCollector::new(&snap, tail);
    if let Some(code) = snap.exit_code {
        return Ok(WaitOutcome::Exited(collector.into_wait_data(code)));
    }
    let Some(mut lease) = with_jobs(lua, |store| store.lease_events(job_id, task_id, plugin))
    else {
        return Ok(WaitOutcome::Unknown);
    };

    let timeout = Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_WAIT_MS));
    let mut deadline = pin!(sleep(timeout));

    // A pump delivers until the wait takes its lease, and only the tail
    // remembers those lines.
    let exit_code = loop {
        let event = tokio::select! {
            biased;
            event = lease.recv() => event,
            () = &mut deadline => None,
        };

        let Some(event) = event else {
            return Ok(WaitOutcome::TimedOut);
        };
        // A failing callback must not abort the wait: the event is already
        // recorded and the exit still needs collecting. Same policy as the
        // detached dispatch pump.
        if let Err(e) = deliver_job_event(lua, job_id, &event).await {
            tracing::warn!(job_id, error = %strip_traceback(&e), "jobwait callback failed");
        }
        match event {
            JobEvent::Stdout(line) => collector.push(true, line.text),
            JobEvent::Stderr(line) => collector.push(false, line.text),
            JobEvent::Exit(code) => break code,
        }
    };

    Ok(WaitOutcome::Exited(collector.into_wait_data(exit_code)))
}

/// The single shape `jobwait` answers with, so its two paths cannot drift
/// apart from the documented keys.
fn wait_result(lua: &Lua, data: WaitData) -> LuaResult<Pair<Table>> {
    let result = lua.create_table()?;
    result.set("stdout", data.stdout.join("\n"))?;
    result.set("stderr", data.stderr.join("\n"))?;
    result.set("exit_code", data.exit_code)?;
    result.set("truncated", data.truncated)?;
    Ok((Some(result), None))
}

/// The failure detail `run` puts on a non-zero exit: trimmed non-empty stdout
/// and stderr joined by a newline, falling back to the exit status.
fn failure_detail(stdout: &[String], stderr: &[String], exit_code: Option<i32>) -> String {
    let out = stdout.join("\n");
    let err = stderr.join("\n");
    let mut parts = Vec::new();
    if !out.trim().is_empty() {
        parts.push(out.trim());
    }
    if !err.trim().is_empty() {
        parts.push(err.trim());
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    match exit_code {
        Some(code) => format!("exited {code}"),
        None => "command failed".to_string(),
    }
}

/// Check whether {name} can be found on `$PATH` or is an absolute path
/// to a file. Returns 1 when found, 0 otherwise (matches Neovim's
/// `vim.fn.executable`).
///
/// @param name string Program name (e.g. `"git"`) or absolute path.
/// @return (integer) `1` if found, `0` otherwise.
/// @example
/// if nigiri.fn.executable("rg") == 1 then
///   -- use ripgrep
/// end
// A file probe over `$PATH`: it answers whether a file exists, never what the
// environment holds, so `fs_read` covers it.
#[lua_fn(guard = FsRead)]
fn executable(_lua: &Lua, name: String) -> LuaResult<i32> {
    let found = env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).any(|dir| dir.join(&name).is_file()))
        .unwrap_or(false)
        || Path::new(&name).is_file();
    Ok(i32::from(found))
}

/// Read the viewport of the focused chat transcript, like Neovim's
/// `vim.fn.winsaveview()`. The transcript is the only scrollable window
/// nigiri has, so there is no window argument.
///
/// `topline` is the 1-based transcript line at the top of the viewport, so
/// the last visible one is `math.min(topline + height - 1, line_count)`.
/// `auto_scroll` has no Vim counterpart: it is true while the transcript
/// follows streaming output.
///
/// @return (table|nil, string|nil) `{topline, line_count, height, auto_scroll}`, or nil and an error.
/// @example
/// local view = nigiri.fn.winsaveview()
/// nigiri.fn.winrestview({ topline = view.topline + 1 })
#[lua_fn]
async fn winsaveview(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
) -> LuaResult<Pair<Table>> {
    let view =
        try_pair!(ui_roundtrip(tx.as_ref(), |reply_tx| UiAction::WinSaveView { reply_tx }).await);
    let t = lua.create_table()?;
    t.set("topline", i64::from(view.scroll_top) + 1)?;
    t.set("line_count", view.line_count)?;
    t.set("height", view.height)?;
    t.set("auto_scroll", view.auto_scroll)?;
    Ok((Some(t), None))
}

/// Scroll the focused chat transcript so that the `topline` field of
/// {view} becomes the top visible line, like Neovim's
/// `vim.fn.winrestview()`. Out of range values are clamped. Other keys are
/// ignored, so a table straight from `winsaveview()` round-trips.
///
/// Scrolling away from the bottom unpins the transcript; landing back at
/// the bottom re-pins it so streaming output keeps following.
///
/// @param view table View to restore. Only `topline` (1-based) is read.
/// @return (boolean|nil, string|nil) true on success, or nil and an error.
/// @example
/// nigiri.fn.winrestview({ topline = 1 })
#[lua_fn]
fn winrestview(
    _lua: &Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    view: Table,
) -> LuaResult<Pair<bool>> {
    let topline = view.opt::<i64>("topline")?.unwrap_or(1);
    let scroll_top = topline.saturating_sub(1).clamp(0, i64::from(u32::MAX)) as u32;
    try_pair!(ui_send(tx.as_ref(), UiAction::WinRestView { scroll_top }));
    Ok((Some(true), None))
}

/// The current mode, like `vim.fn.mode()`: `"i"` while the chat input has
/// the keyboard and takes typed text, `"n"` otherwise. See
/// [Modes](/docs/lua-api/#modes). Always `"n"` without a UI.
///
/// @return (string) `"n"` or `"i"`.
/// @example
/// nigiri.keymap.set({ "n", "i" }, "<M-m>", function()
///   nigiri.ui.set_mode(nigiri.fn.mode() == "n" and "i" or "n")
/// end)
#[lua_fn]
fn mode(lua: &Lua) -> LuaResult<&'static str> {
    let mode = lua
        .app_data_ref::<KeymapWriter>()
        .map_or(InputMode::Normal, |writer| writer.mode.get());
    Ok(mode.letter())
}

lua_table! {
    /// Process and environment helpers, modeled after Neovim's `vim.fn` job
    /// control. Use these to run shell commands, wait for output, and check
    /// whether programs are installed.
    ///
    /// ```lua
    /// local id = nigiri.fn.jobstart("git status", {
    ///   on_exit = function(_, code) print("done: " .. code) end,
    /// })
    /// ```
    "nigiri.fn" => pub(crate) fn create_fn_table(
        plugin: Arc<str>,
        perms: &PluginPermissions,
        grants: PluginPermissions,
        tx: Option<UnboundedSender<UiAction>>,
    ), DOCS [
        jobstart(perms, plugin, grants), jobstop(perms, plugin), jobforget(perms, plugin),
        jobwait(perms, plugin), run(perms, plugin, grants),
        jobinfo(perms, plugin), joblist(perms, plugin),
        jobattach(perms, plugin), jobfind(perms, plugin),
        chansend(perms, plugin), chanclose(perms, plugin),
        executable(perms),
        winsaveview(tx), winrestview(tx), mode,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::util::command::{NO_UI_ERR, WinView};
    use futures::FutureExt;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::mpsc::unbounded_channel;

    const TEST_PLUGIN: &str = "test-plugin";
    /// Can't exit while a test runs, so only the code under test ends it.
    const SLEEPING_JOB: &str = "sleep 600";
    const LONG_WAIT_MS: u64 = 600_000;

    fn lua_with_view(tx: Option<UnboundedSender<UiAction>>) -> Lua {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        winsaveview__register(&t, &lua, tx.clone()).unwrap();
        winrestview__register(&t, &lua, tx).unwrap();
        lua.globals().set("f", t).unwrap();
        lua
    }

    #[test_case::test_case("return f.winsaveview()" ; "winsaveview")]
    #[test_case::test_case("return f.winrestview({ topline = 3 })" ; "winrestview")]
    #[tokio::test]
    async fn view_without_ui_returns_error_pair(code: &str) {
        let lua = lua_with_view(None);
        let (val, err): (Value, Option<String>) = lua.load(code).eval_async().await.unwrap();
        assert!(val.is_nil());
        assert_eq!(err.as_deref(), Some(NO_UI_ERR));
    }

    #[test]
    fn chansend_accepts_an_empty_list() {
        let lua = Lua::new();
        let empty = lua.create_table().unwrap();
        assert!(chansend_bytes(&empty).unwrap().is_empty());
    }

    #[test_case::test_case("return { [2] = 'b' }" ; "missing_first_item")]
    #[test_case::test_case("return { [0] = 'a' }" ; "zero_index")]
    #[test_case::test_case("return { [1] = 'a', [3] = 'c' }" ; "hole_in_the_middle")]
    #[test_case::test_case("return { key = 'x' }" ; "a_map")]
    #[test_case::test_case("return { [1] = 'a', key = 'b' }" ; "mixed")]
    fn chansend_rejects_tables_that_are_not_a_list(source: &str) {
        let lua = Lua::new();
        let lines = lua.load(source).eval::<Table>().unwrap();
        let err = chansend_bytes(&lines).unwrap_err();
        assert!(err.to_string().contains(CHANSEND_DATA_ERR), "{err:?}");
    }

    #[test]
    fn chansend_sends_a_list_as_bytes() {
        let lua = Lua::new();
        let lines = lua
            .load("return { 'first', 42, 'a\\nb' }")
            .eval::<Table>()
            .unwrap();
        assert_eq!(chansend_bytes(&lines).unwrap(), b"first\n42\na\0b");
    }

    #[tokio::test]
    async fn winsaveview_reports_the_viewport_one_based() {
        const SCROLL_TOP: u32 = 6;
        const LINE_COUNT: u32 = 100;
        const HEIGHT: u16 = 24;

        let (tx, mut rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_view(Some(tx));
        std::thread::spawn(move || {
            let Some(UiAction::WinSaveView { reply_tx }) = rx.blocking_recv() else {
                panic!("expected winsaveview request");
            };
            let sent = reply_tx.send(WinView {
                scroll_top: SCROLL_TOP,
                line_count: LINE_COUNT,
                height: HEIGHT,
                auto_scroll: false,
            });
            assert!(sent.is_ok());
        });
        let (view, err): (Table, Option<String>) = lua
            .load("return f.winsaveview()")
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(view.get::<u32>("topline").unwrap(), SCROLL_TOP + 1);
        assert_eq!(view.get::<u32>("line_count").unwrap(), LINE_COUNT);
        assert_eq!(view.get::<u16>("height").unwrap(), HEIGHT);
        assert!(!view.get::<bool>("auto_scroll").unwrap());
    }

    #[test_case::test_case("{ topline = 12 }", 11 ; "explicit_topline")]
    #[test_case::test_case("{}", 0 ; "missing_topline_defaults_to_first_line")]
    #[test_case::test_case("{ topline = -5 }", 0 ; "below_range_clamps_to_first_line")]
    #[tokio::test]
    async fn winrestview_forwards_zero_based_scroll_top(arg: &str, expected: u32) {
        let (tx, mut rx) = unbounded_channel::<UiAction>();
        let lua = lua_with_view(Some(tx));
        let (ok, err): (bool, Option<String>) = lua
            .load(format!("return f.winrestview({arg})"))
            .eval_async()
            .await
            .unwrap();
        assert!(ok);
        assert_eq!(err, None);
        let Some(UiAction::WinRestView { scroll_top }) = rx.recv().await else {
            panic!("expected winrestview request");
        };
        assert_eq!(scroll_top, expected);
    }

    enum Abandoned {
        /// `call_async` ends the Lua call the moment its future drops.
        HostCall,
        /// The shape of #1345: a coroutine the plugin made, which only the
        /// collector ever frees.
        PluginCoroutine,
    }

    #[test_case::test_case(Abandoned::HostCall ; "host_call")]
    #[test_case::test_case(Abandoned::PluginCoroutine ; "plugin_coroutine")]
    #[tokio::test]
    async fn abandoned_jobwait_releases_the_job(abandoned: Abandoned) {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        jobwait__register(
            &t,
            &lua,
            &PluginPermissions::trusted(),
            Arc::from(TEST_PLUGIN),
        )
        .unwrap();
        lua.globals().set("f", t).unwrap();
        let owner = JobOwner::Plugin(Arc::from(TEST_PLUGIN));
        let id = with_jobs(&lua, |store| store.start(JobSpec::new(owner, SLEEPING_JOB))).unwrap();
        let wait_src = format!("function() f.jobwait({id}, {LONG_WAIT_MS}) end");

        match abandoned {
            Abandoned::HostCall => {
                let wait: Function = lua.load(format!("return {wait_src}")).eval().unwrap();
                assert!(
                    wait.call_async::<()>(()).now_or_never().is_none(),
                    "jobwait must park"
                );
            }
            Abandoned::PluginCoroutine => {
                let resume = format!("coroutine.resume(coroutine.create({wait_src}))");
                lua.load(resume).exec_async().await.unwrap();
                lua.gc_collect().unwrap();
                lua.gc_collect().unwrap();
            }
        }

        assert!(
            with_jobs(&lua, |store| store.lease_events(id, None, TEST_PLUGIN)).is_some(),
            "the abandoned wait must free the job"
        );
    }

    fn lua_with_run(perms: PluginPermissions, grants: PluginPermissions) -> Lua {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        run__register(&t, &lua, &perms, Arc::from(TEST_PLUGIN), grants).unwrap();
        lua.globals().set("f", t).unwrap();
        lua
    }

    fn run_allowed() -> PluginPermissions {
        PluginPermissions::from_approved(["run"])
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_collects_output_and_status() {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let (result, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf 'hello\n'; printf 'oops\n' >&2" })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert!(result.get::<bool>("ok").unwrap());
        assert_eq!(result.get::<i32>("exit_code").unwrap(), 0);
        assert_eq!(result.get::<String>("stdout").unwrap(), "hello");
        assert_eq!(result.get::<String>("stderr").unwrap(), "oops");
        assert!(!result.get::<bool>("truncated").unwrap());
        assert!(result.get::<Value>("detail").unwrap().is_nil());

        let (failed, err): (Table, Option<String>) = lua
            .load(
                r#"return f.run({ "sh", "-c", "printf 'bad\n'; printf 'errored\n' >&2; exit 3" })"#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert!(!failed.get::<bool>("ok").unwrap());
        assert_eq!(failed.get::<i32>("exit_code").unwrap(), 3);
        assert_eq!(failed.get::<String>("detail").unwrap(), "bad\nerrored");

        let (silent, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "exit 7" })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert!(!silent.get::<bool>("ok").unwrap());
        assert_eq!(silent.get::<String>("detail").unwrap(), "exited 7");
    }

    #[test_case::test_case(r#"return f.run("echo hi")"# ; "shell_string")]
    #[test_case::test_case(r#"return f.run({})"# ; "empty_argv")]
    #[tokio::test]
    async fn run_rejects_invalid_argv(source: &str) {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let err = lua
            .load(source)
            .eval_async::<()>()
            .await
            .expect_err("argv must be rejected");
        assert!(err.to_string().contains("run:"), "{err}");
    }

    #[tokio::test]
    async fn run_rejects_non_string_argv_items() {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let result = lua
            .load(r#"return f.run({ "echo", 42 })"#)
            .eval_async::<()>()
            .await;
        assert!(result.is_err(), "non-string argv item must raise");
    }

    #[test_case::test_case(
        r#"return f.run({ "true" }, { bogus = 1 })"#, "unknown field" ; "unknown_option"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { tail = 1025 })"#, "tail must be in 0..=1024" ; "tail_too_large"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { tail = -1 })"#, "tail must be in 0..=1024" ; "tail_negative"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { env = { A = 1 } })"#, "env value" ; "env_value_type"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { env = "A=1" })"#, "env must be" ; "env_not_a_table"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { timeout_ms = -1 })"#, "timeout_ms" ; "negative_timeout"
    )]
    #[tokio::test]
    async fn run_validates_options(source: &str, expected: &str) {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let err = lua
            .load(source)
            .eval_async::<()>()
            .await
            .expect_err("invalid option must raise");
        assert!(err.to_string().contains(expected), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_discards_stdout_when_false() {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let (result, err): (Table, Option<String>) = lua
            .load(
                r#"return f.run({ "sh", "-c", "printf 'hidden'; printf 'shown' >&2" }, { stdout = false })"#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert!(result.get::<bool>("ok").unwrap());
        assert_eq!(result.get::<String>("stdout").unwrap(), "");
        assert_eq!(result.get::<String>("stderr").unwrap(), "shown");
        assert!(result.get::<bool>("truncated").unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_ignores_a_nil_stdout_option() {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        lua.globals().set("NIL", Value::NULL).unwrap();
        let (result, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf kept" }, { stdout = NIL })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(result.get::<String>("stdout").unwrap(), "kept");
        assert!(!result.get::<bool>("truncated").unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_keeps_only_the_requested_tail() {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let (bounded, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf 'a\nb\n'" }, { tail = 1 })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(bounded.get::<String>("stdout").unwrap(), "b");
        assert!(bounded.get::<bool>("truncated").unwrap());

        let (whole, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf 'a\nb\n'" }, { tail = 2 })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(whole.get::<String>("stdout").unwrap(), "a\nb");
        assert!(!whole.get::<bool>("truncated").unwrap());

        let (disabled, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf 'a\nb\n'" }, { tail = 0 })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(disabled.get::<String>("stdout").unwrap(), "");
        assert!(disabled.get::<bool>("truncated").unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_redirects_stdout_to_a_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("out.txt");
        let grants = PluginPermissions::from_approved(["run", "fs_write"]);
        let lua = lua_with_run(grants.clone(), grants);
        let source = format!(
            r#"return f.run({{ "sh", "-c", "printf 'saved\n'" }}, {{ stdout = {:?} }})"#,
            path.to_str().unwrap()
        );
        let (result, err): (Table, Option<String>) = lua.load(source).eval_async().await.unwrap();
        assert_eq!(err, None);
        assert!(result.get::<bool>("ok").unwrap());
        assert_eq!(result.get::<String>("stdout").unwrap(), "");
        assert!(result.get::<bool>("truncated").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "saved\n");
    }

    #[tokio::test]
    async fn run_stdout_path_requires_fs_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("out.txt");
        let grants = run_allowed();
        let lua = lua_with_run(grants.clone(), grants);
        let source = format!(
            r#"return f.run({{ "true" }}, {{ stdout = {:?} }})"#,
            path.to_str().unwrap()
        );
        let err = lua
            .load(source)
            .eval_async::<()>()
            .await
            .expect_err("stdout path must require fs_write");
        assert!(err.to_string().contains("permission denied"), "{err}");
    }

    #[tokio::test]
    async fn run_requires_the_run_permission() {
        let lua = lua_with_run(PluginPermissions::denied(), PluginPermissions::trusted());
        let err = lua
            .load(r#"return f.run({ "true" })"#)
            .eval_async::<()>()
            .await
            .expect_err("run must require the run permission");
        assert!(err.to_string().contains("permission denied"), "{err}");
    }

    #[tokio::test]
    async fn run_reports_a_spawn_failure() {
        let perms = run_allowed();
        let lua = lua_with_run(perms.clone(), perms);
        let (result, err): (Value, Option<String>) = lua
            .load(r#"return f.run({ "nigiri-no-such-binary-xyz" })"#)
            .eval_async()
            .await
            .unwrap();
        assert!(result.is_nil());
        let err = err.unwrap();
        assert!(
            err.starts_with("could not start nigiri-no-such-binary-xyz:"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_times_out_and_kills_the_process() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_path = dir.path().join("pid");
        let grants = run_allowed();
        let lua = lua_with_run(grants.clone(), grants);
        let source = format!(
            r#"return f.run({{ "sh", "-c", "echo $$ > \"$1\"; exec sleep 60", "sh", {:?} }}, {{ timeout_ms = 1000 }})"#,
            pid_path.to_str().unwrap()
        );
        let (result, err): (Value, Option<String>) = lua.load(source).eval_async().await.unwrap();
        assert!(result.is_nil());
        let err = err.unwrap();
        assert!(
            err.contains("sh did not finish: jobwait: timed out"),
            "{err}"
        );

        let pid: u32 = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let mut gone = false;
        for _ in 0..100 {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("kill -0 {pid}"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            if !status.success() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "timed-out process {pid} is still alive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_timeout_still_kills_after_the_wait_is_dropped() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_path = dir.path().join("pid");
        let grants = run_allowed();
        let lua = lua_with_run(grants.clone(), grants);
        let source = format!(
            r#"return function() return f.run({{ "sh", "-c", "echo $$ > \"$1\"; exec sleep 60", "sh", {:?} }}, {{ timeout_ms = 500 }}) end"#,
            pid_path.to_str().unwrap()
        );
        let start: Function = lua.load(source).eval().unwrap();
        assert!(
            start.call_async::<Value>(()).now_or_never().is_none(),
            "run must park while the command sleeps"
        );

        let pid = {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_path)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the command never wrote its pid"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        let mut gone = false;
        for _ in 0..200 {
            let alive = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("kill -0 {pid}"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            gone,
            "the process must still be killed at timeout_ms after cancellation"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_defaults_to_plugin_scope_without_an_active_task() {
        let grants = run_allowed();
        let lua = lua_with_run(grants.clone(), grants);
        assert!(active_task_id(&lua).is_none());
        assert!(job_task_id(&lua).is_none());
        let (result, err): (Table, Option<String>) = lua
            .load(r#"return f.run({ "sh", "-c", "printf ok" })"#)
            .eval_async()
            .await
            .unwrap();
        assert_eq!(err, None);
        assert_eq!(result.get::<String>("stdout").unwrap(), "ok");
    }

    #[test_case::test_case(
        r#"return f.run({ "true" }, { scope = "bogus" })"#, "run: unknown scope" ; "unknown_scope"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { scope = 42 })"#, "run: scope must be" ; "wrong_scope_type"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { scope = { foo = "x" } })"#, "run: table scope must be" ; "bad_scope_table"
    )]
    #[test_case::test_case(
        r#"return f.run({ "true" }, { scope = "task" })"#, "run: no active task" ; "task_without_active_task"
    )]
    #[tokio::test]
    async fn run_validates_explicit_scope(source: &str, expected: &str) {
        let lua = lua_with_run(PluginPermissions::trusted(), PluginPermissions::trusted());
        let err = lua
            .load(source)
            .eval_async::<()>()
            .await
            .expect_err("invalid scope must raise");
        assert!(err.to_string().contains(expected), "{err}");
    }
}
