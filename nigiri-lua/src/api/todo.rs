//! `nigiri.todo`: Taskwarrior-compatible task storage for plugins, backed by
//! taskchampion (a sqlite task database on disk).

use mlua::{Lua, Result as LuaResult, Table, Value};
use nigiri_lua_macro::{lua_fn, lua_table};
use taskchampion::chrono::{DateTime, NaiveDate, Utc};
use taskchampion::storage::AccessMode;
use taskchampion::{Operation, Operations, Replica, SqliteStorage, Status, Tag, Task, Uuid};

use crate::api::fs::make_absolute;
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::plugin_permissions::PluginPermissions;
use nigiri_storage::id::NigiriId;

const TASK_NOT_FOUND_ERR: &str = "task not found";
const NOTHING_TO_UNDO_ERR: &str = "nothing to undo";
const UNDO_FAILED_ERR: &str = "cannot undo: the database changed since the operations to undo ran";
const INVALID_DATE_ERR: &str = "invalid date";
const FRACTIONAL_DATE_ERR: &str = "not a whole number of seconds";
const INVALID_STATUS_ERR: &str = "invalid status";
const INVALID_UUID_ERR: &str = "invalid uuid";
const CONFIG_STATUS: &str = "config";
const DATE_ONLY_FMT: &str = "%Y-%m-%d";
const PROJECT_FIELD: &str = "project";
const START_FIELD: &str = "start";
const END_FIELD: &str = "end";
const ADD_FIELDS: [&str; 8] = [
    "status",
    "tags",
    "project",
    "priority",
    "due",
    "wait",
    "scheduled",
    "depends",
];
const LIST_FIELDS: [&str; 1] = ["status"];
const MODIFY_FIELDS: [&str; 9] = [
    "description",
    "status",
    "project",
    "priority",
    "due",
    "wait",
    "scheduled",
    "add_tags",
    "remove_tags",
];

fn tc_err(error: taskchampion::Error) -> String {
    error.to_string()
}

/// Open the sqlite db inside {path}, a directory. A write opens read-write
/// and creates the directory when missing; a read refuses to, so a missing
/// db is an error instead of a silent empty list.
async fn open(path: &str, write: bool) -> Result<Replica<SqliteStorage>, String> {
    let directory = make_absolute(path)?;
    let access = if write {
        AccessMode::ReadWrite
    } else {
        AccessMode::ReadOnly
    };
    SqliteStorage::new(directory, access, write)
        .await
        .map(Replica::new)
        .map_err(tc_err)
}

fn parse_uuid(text: &str) -> Result<Uuid, String> {
    Uuid::parse_str(text).map_err(|_| format!("{INVALID_UUID_ERR}: {text:?}"))
}

fn parse_status(text: &str) -> Result<Status, String> {
    match text {
        "pending" => Ok(Status::Pending),
        "completed" => Ok(Status::Completed),
        "deleted" => Ok(Status::Deleted),
        "recurring" => Ok(Status::Recurring),
        other => Err(format!("{INVALID_STATUS_ERR}: {other:?}")),
    }
}

fn parse_tags(tags: &[String]) -> Result<Vec<Tag>, String> {
    tags.iter()
        .map(|tag| Tag::try_from(tag.as_str()).map_err(|e| e.to_string()))
        .collect()
}

/// A date: unix seconds (integer), an RFC 3339 timestamp, or `YYYY-MM-DD`,
/// read as UTC.
fn parse_datetime(value: &Value) -> Result<DateTime<Utc>, String> {
    match value {
        Value::Integer(secs) => checked_timestamp(*secs),
        Value::Number(secs) if secs.fract() != 0.0 => {
            Err(format!("{INVALID_DATE_ERR}: {secs} {FRACTIONAL_DATE_ERR}"))
        }
        Value::Number(secs) => checked_timestamp(*secs as i64),
        Value::String(text) => parse_datetime_str(&text.to_string_lossy()),
        other => Err(format!("{INVALID_DATE_ERR}: {}", other.type_name())),
    }
}

/// `taskchampion::utc_timestamp` panics on seconds outside chrono's range.
fn checked_timestamp(secs: i64) -> Result<DateTime<Utc>, String> {
    DateTime::from_timestamp(secs, 0).ok_or_else(|| format!("{INVALID_DATE_ERR}: {secs}"))
}

fn parse_datetime_str(text: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(datetime) = DateTime::parse_from_rfc3339(text) {
        return Ok(datetime.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(text, DATE_ONLY_FMT)
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|midnight| midnight.and_utc())
        .ok_or_else(|| format!("{INVALID_DATE_ERR}: {text:?}"))
}

/// An optional date field on an opts table: absent or `nigiri.NIL` is unset.
fn opt_date(opts: Option<&Table>, key: &str) -> LuaResult<Option<DateTime<Utc>>> {
    match opts.opt::<Value>(key)? {
        Some(value) => parse_datetime(&value)
            .map(Some)
            .map_err(mlua::Error::external),
        None => Ok(None),
    }
}

type DateSetter =
    fn(&mut Task, Option<DateTime<Utc>>, &mut Operations) -> Result<(), taskchampion::Error>;

/// A date field of a `modify` changes table: absent leaves the date alone,
/// `nigiri.NIL` clears it, anything else sets it.
fn apply_date(
    task: &mut Task,
    ops: &mut Operations,
    value: Value,
    setter: DateSetter,
) -> Result<(), String> {
    let date = match value {
        Value::Nil => return Ok(()),
        sentinel if sentinel == Value::NULL => None,
        other => Some(parse_datetime(&other)?),
    };
    setter(task, date, ops).map_err(tc_err)
}

fn status_to_str(status: &Status) -> &str {
    match status {
        Status::Pending => "pending",
        Status::Completed => "completed",
        Status::Deleted => "deleted",
        Status::Recurring => "recurring",
        Status::Unknown(value) => value,
    }
}

fn task_to_lua(lua: &Lua, task: &Task) -> LuaResult<Table> {
    let out = lua.create_table()?;
    out.set("uuid", task.get_uuid().to_string())?;
    out.set("status", status_to_str(&task.get_status()))?;
    out.set("description", task.get_description())?;
    if let Some(project) = task.get_value(PROJECT_FIELD) {
        out.set("project", project)?;
    }
    if !task.get_priority().is_empty() {
        out.set("priority", task.get_priority())?;
    }
    let tags = lua.create_table()?;
    let mut tag_names: Vec<String> = task
        .get_tags()
        .filter(|tag| !tag.is_synthetic())
        .map(|tag| tag.to_string())
        .collect();
    tag_names.sort();
    for (idx, tag) in tag_names.iter().enumerate() {
        tags.raw_set(idx + 1, tag.as_str())?;
    }
    out.set("tags", tags)?;
    let annotations = lua.create_table()?;
    for (idx, annotation) in task.get_annotations().enumerate() {
        let entry = lua.create_table()?;
        entry.set("entry", annotation.entry.timestamp())?;
        entry.set("description", annotation.description)?;
        annotations.raw_set(idx + 1, entry)?;
    }
    out.set("annotations", annotations)?;
    let depends = lua.create_table()?;
    for (idx, dep) in task.get_dependencies().enumerate() {
        depends.raw_set(idx + 1, dep.to_string())?;
    }
    out.set("depends", depends)?;
    if let Some(entry) = task.get_entry() {
        out.set("entry", entry.timestamp())?;
    }
    if let Some(wait) = task.get_wait() {
        out.set("wait", wait.timestamp())?;
    }
    if let Some(scheduled) = task.get_scheduled() {
        out.set("scheduled", scheduled.timestamp())?;
    }
    if let Some(due) = task.get_due() {
        out.set("due", due.timestamp())?;
    }
    if let Some(start) = task.get_timestamp(START_FIELD) {
        out.set("start", start.timestamp())?;
    }
    if let Some(end) = task.get_timestamp(END_FIELD) {
        out.set("end", end.timestamp())?;
    }
    if let Some(modified) = task.get_modified() {
        out.set("modified", modified.timestamp())?;
    }
    Ok(out)
}

/// Create a task in the database at {path}. Requires `fs_write`.
///
/// Every mutating call is one undo step, so `nigiri.todo.undo` removes the
/// task again. The database directory is created with the task; reads on a
/// missing one are an error. A task table carries `uuid`, `status`,
/// `description`, `tags`, `annotations`, `depends` (uuid array), optional
/// `project` and `priority`, and `entry`, `wait`, `scheduled`, `due`,
/// `start`, `end`, `modified` as unix seconds.
///
/// {opts} fields:
///   `status` (string) One of "pending" (default), "completed", "deleted", "recurring".
///   `tags` (string[]) Tags to set on the task.
///   `project` (string) Project the task belongs to.
///   `priority` (string) Priority, such as "H".
///   `depends` (string[]) UUIDs of tasks this one waits on.
///   `due` (integer|string) Unix seconds, an RFC 3339 timestamp, or a
///     `YYYY-MM-DD` date, read as UTC.
///   `wait` (integer|string) Same formats as `due`.
///   `scheduled` (integer|string) Same formats as `due`.
///
/// @param path string Directory holding `taskchampion.sqlite3`. `~/` expands, relative paths resolve from the cwd.
/// @param description string One-line description of the task.
/// @param opts table? Options (see above).
/// @return (table?, string?) The new task, or nil plus an error message.
/// @example
/// local task, err = nigiri.todo.add(dir, "ship the release", {
///   tags = { "work" }, priority = "H", due = "2026-12-31",
/// })
/// if not task then return nil, err end
/// print(task.uuid, task.status) -- "<uuid>"  "pending"
#[lua_fn(guard = FsWrite)]
async fn add(
    lua: Lua,
    path: String,
    description: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    if let Some(opts) = &opts {
        reject_unknown_fields(opts, &ADD_FIELDS, "nigiri.todo.add")?;
    }
    let status = match opts.as_ref().opt::<String>("status")? {
        Some(text) => try_pair!(parse_status(&text)),
        None => Status::Pending,
    };
    let tags: Vec<String> = opts.as_ref().opt("tags")?.unwrap_or_default();
    let tags = try_pair!(parse_tags(&tags));
    let depends: Vec<String> = opts.as_ref().opt("depends")?.unwrap_or_default();
    let depends = try_pair!(
        depends
            .iter()
            .map(|uuid| parse_uuid(uuid))
            .collect::<Result<Vec<_>, _>>()
    );
    let project = opts.as_ref().opt::<String>("project")?;
    let priority = opts.as_ref().opt::<String>("priority")?;
    let due = try_pair!(opt_date(opts.as_ref(), "due"));
    let wait = try_pair!(opt_date(opts.as_ref(), "wait"));
    let scheduled = try_pair!(opt_date(opts.as_ref(), "scheduled"));

    let mut replica = try_pair!(open(&path, true).await);
    let uuid = Uuid::from_bytes(*NigiriId::generate().as_bytes());
    let mut ops: Operations = vec![Operation::UndoPoint];
    let mut task = try_pair!(replica.create_task(uuid, &mut ops).await.map_err(tc_err));
    try_pair!(task.set_description(description, &mut ops).map_err(tc_err));
    try_pair!(task.set_status(status, &mut ops).map_err(tc_err));
    try_pair!(task.set_entry(Some(Utc::now()), &mut ops).map_err(tc_err));
    if let Some(project) = project {
        try_pair!(
            task.set_value(PROJECT_FIELD, Some(project), &mut ops)
                .map_err(tc_err)
        );
    }
    if let Some(priority) = priority {
        try_pair!(task.set_priority(priority, &mut ops).map_err(tc_err));
    }
    for tag in &tags {
        try_pair!(task.add_tag(tag, &mut ops).map_err(tc_err));
    }
    for dep in depends {
        try_pair!(task.add_dependency(dep, &mut ops).map_err(tc_err));
    }
    if let Some(due) = due {
        try_pair!(task.set_due(Some(due), &mut ops).map_err(tc_err));
    }
    if let Some(wait) = wait {
        try_pair!(task.set_wait(Some(wait), &mut ops).map_err(tc_err));
    }
    if let Some(scheduled) = scheduled {
        try_pair!(
            task.set_scheduled(Some(scheduled), &mut ops)
                .map_err(tc_err)
        );
    }
    try_pair!(replica.commit_operations(ops).await.map_err(tc_err));
    Ok((Some(task_to_lua(&lua, &task)?), None))
}

/// List tasks, sorted by uuid for a stable order. Requires `fs_read`.
///
/// {opts} fields:
///   `status` (string) Only tasks with this status, one of "pending",
///     "completed", "deleted", "recurring".
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @param opts table? Options (see above).
/// @return (table?, string?) Array of task tables, or nil plus an error message.
/// @example
/// local tasks, err = nigiri.todo.list(dir, { status = "pending" })
/// if not tasks then return nil, err end
/// for _, task in ipairs(tasks) do print(task.description) end
#[lua_fn(guard = FsRead)]
async fn list(lua: Lua, path: String, opts: Option<Table>) -> LuaResult<Pair<Table>> {
    if let Some(opts) = &opts {
        reject_unknown_fields(opts, &LIST_FIELDS, "nigiri.todo.list")?;
    }
    let status = match opts.as_ref().opt::<String>("status")? {
        Some(text) => Some(try_pair!(parse_status(&text))),
        None => None,
    };
    let mut replica = try_pair!(open(&path, false).await);
    let mut tasks: Vec<Task> = try_pair!(replica.all_tasks().await.map_err(tc_err))
        .into_values()
        .collect();
    tasks.sort_by_key(|task| task.get_uuid());
    let out = lua.create_table()?;
    for task in &tasks {
        if matches!(task.get_status(), Status::Unknown(status) if status == CONFIG_STATUS) {
            continue;
        }
        if status.as_ref().is_some_and(|s| task.get_status() != *s) {
            continue;
        }
        out.push(task_to_lua(&lua, task)?)?;
    }
    Ok((Some(out), None))
}

/// Get one task by uuid. Requires `fs_read`.
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @param uuid string Task uuid.
/// @return (table?, string?) The task, or nil plus an error message ("task not found: <uuid>").
/// @example
/// local task, err = nigiri.todo.get(dir, uuid)
/// if not task then return nil, err end
/// print(task.status, task.description)
#[lua_fn(guard = FsRead)]
async fn get(lua: Lua, path: String, uuid: String) -> LuaResult<Pair<Table>> {
    let uuid = try_pair!(parse_uuid(&uuid));
    let mut replica = try_pair!(open(&path, false).await);
    let task = try_pair!(replica.get_task(uuid).await.map_err(tc_err));
    let Some(task) = task else {
        return Ok(err_pair(format!("{TASK_NOT_FOUND_ERR}: {uuid}")));
    };
    Ok((Some(task_to_lua(&lua, &task)?), None))
}

/// Change fields of a task. Requires `fs_read` and `fs_write`.
///
/// Only the fields present change, and the call is one undo step. `modified`
/// is updated automatically. An empty {changes} table leaves the task alone
/// without recording an undo step.
///
/// {changes} fields:
///   `description` (string) New description.
///   `status` (string) New status, one of "pending", "completed", "deleted", "recurring".
///   `project` (string) New project.
///   `priority` (string) New priority.
///   `due` (integer|string) New date (unix seconds, RFC 3339, or `YYYY-MM-DD`),
///     or `nigiri.NIL` to clear it.
///   `wait` (integer|string) Same as `due`.
///   `scheduled` (integer|string) Same as `due`.
///   `add_tags`, `remove_tags` (string[]) Tags to add or remove.
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @param uuid string Task uuid.
/// @param changes table Fields to change (see above).
/// @return (table?, string?) The updated task, or nil plus an error message.
/// @example
/// local task, err = nigiri.todo.modify(dir, uuid, { due = "2027-01-15", add_tags = { "next" } })
/// if not task then return nil, err end
#[lua_fn(guard = [FsRead, FsWrite])]
async fn modify(lua: Lua, path: String, uuid: String, changes: Table) -> LuaResult<Pair<Table>> {
    reject_unknown_fields(&changes, &MODIFY_FIELDS, "nigiri.todo.modify")?;
    let uuid = try_pair!(parse_uuid(&uuid));
    let status = match changes.opt::<String>("status")? {
        Some(text) => Some(try_pair!(parse_status(&text))),
        None => None,
    };
    let description = changes.opt::<String>("description")?;
    let project = changes.opt::<String>("project")?;
    let priority = changes.opt::<String>("priority")?;
    let add_tags: Vec<String> = changes.opt("add_tags")?.unwrap_or_default();
    let add_tags = try_pair!(parse_tags(&add_tags));
    let remove_tags: Vec<String> = changes.opt("remove_tags")?.unwrap_or_default();
    let remove_tags = try_pair!(parse_tags(&remove_tags));

    let mut replica = try_pair!(open(&path, true).await);
    let Some(mut task) = try_pair!(replica.get_task(uuid).await.map_err(tc_err)) else {
        return Ok(err_pair(format!("{TASK_NOT_FOUND_ERR}: {uuid}")));
    };
    let mut ops: Operations = Vec::new();
    if let Some(description) = description {
        try_pair!(task.set_description(description, &mut ops).map_err(tc_err));
    }
    if let Some(status) = status {
        try_pair!(task.set_status(status, &mut ops).map_err(tc_err));
    }
    if let Some(project) = project {
        try_pair!(
            task.set_value(PROJECT_FIELD, Some(project), &mut ops)
                .map_err(tc_err)
        );
    }
    if let Some(priority) = priority {
        try_pair!(task.set_priority(priority, &mut ops).map_err(tc_err));
    }
    for tag in &add_tags {
        try_pair!(task.add_tag(tag, &mut ops).map_err(tc_err));
    }
    for tag in &remove_tags {
        try_pair!(task.remove_tag(tag, &mut ops).map_err(tc_err));
    }
    try_pair!(apply_date(
        &mut task,
        &mut ops,
        changes.get::<Value>("due")?,
        Task::set_due
    ));
    try_pair!(apply_date(
        &mut task,
        &mut ops,
        changes.get::<Value>("wait")?,
        Task::set_wait
    ));
    try_pair!(apply_date(
        &mut task,
        &mut ops,
        changes.get::<Value>("scheduled")?,
        Task::set_scheduled
    ));
    if ops.is_empty() {
        return Ok((Some(task_to_lua(&lua, &task)?), None));
    }
    ops.insert(0, Operation::UndoPoint);
    try_pair!(replica.commit_operations(ops).await.map_err(tc_err));
    Ok((Some(task_to_lua(&lua, &task)?), None))
}

/// Mark a task completed. Requires `fs_read` and `fs_write`.
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @param uuid string Task uuid.
/// @return (table?, string?) The completed task, or nil plus an error message.
/// @example
/// local task, err = nigiri.todo.done(dir, uuid)
/// if not task then return nil, err end
/// assert(task.status == "completed")
#[lua_fn(guard = [FsRead, FsWrite])]
async fn done(lua: Lua, path: String, uuid: String) -> LuaResult<Pair<Table>> {
    let uuid = try_pair!(parse_uuid(&uuid));
    let mut replica = try_pair!(open(&path, true).await);
    let Some(mut task) = try_pair!(replica.get_task(uuid).await.map_err(tc_err)) else {
        return Ok(err_pair(format!("{TASK_NOT_FOUND_ERR}: {uuid}")));
    };
    let mut ops: Operations = vec![Operation::UndoPoint];
    try_pair!(task.done(&mut ops).map_err(tc_err));
    try_pair!(replica.commit_operations(ops).await.map_err(tc_err));
    Ok((Some(task_to_lua(&lua, &task)?), None))
}

/// Delete a task: Taskwarrior's soft delete, setting status "deleted", so
/// `nigiri.todo.undo` brings it back. Requires `fs_write`.
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @param uuid string Task uuid.
/// @return (true?, string?) `true`, or nil plus an error message.
/// @example
/// local ok, err = nigiri.todo.delete(dir, uuid)
/// if not ok then return nil, err end
#[lua_fn(guard = FsWrite)]
async fn delete(_lua: Lua, path: String, uuid: String) -> LuaResult<Pair<bool>> {
    let uuid = try_pair!(parse_uuid(&uuid));
    let mut replica = try_pair!(open(&path, true).await);
    let Some(mut task) = try_pair!(replica.get_task(uuid).await.map_err(tc_err)) else {
        return Ok(err_pair(format!("{TASK_NOT_FOUND_ERR}: {uuid}")));
    };
    let mut ops: Operations = vec![Operation::UndoPoint];
    try_pair!(task.set_status(Status::Deleted, &mut ops).map_err(tc_err));
    try_pair!(replica.commit_operations(ops).await.map_err(tc_err));
    Ok((Some(true), None))
}

/// Revert the most recent `add`, `modify`, `done` or `delete`; each of those
/// records one undo step, except an empty `modify`, which records none.
/// Requires `fs_write`.
///
/// @param path string Directory holding `taskchampion.sqlite3`.
/// @return (true?, string?) `true`, or nil plus an error message ("nothing to undo").
/// @example
/// local ok, err = nigiri.todo.undo(dir)
/// if not ok then return nil, err end
#[lua_fn(guard = FsWrite)]
async fn undo(_lua: Lua, path: String) -> LuaResult<Pair<bool>> {
    let mut replica = try_pair!(open(&path, true).await);
    let ops = try_pair!(replica.get_undo_operations().await.map_err(tc_err));
    if ops.is_empty() {
        return Ok(err_pair(NOTHING_TO_UNDO_ERR));
    }
    let undone = try_pair!(
        replica
            .commit_reversed_operations(ops)
            .await
            .map_err(tc_err)
    );
    if !undone {
        return Ok(err_pair(UNDO_FAILED_ERR));
    }
    Ok((Some(true), None))
}

lua_table! {
    /// Taskwarrior-compatible task storage for plugins, backed by taskchampion:
    /// a database is a directory holding one `taskchampion.sqlite3`, the same
    /// format Taskwarrior 3 uses.
    ///
    /// Every function takes the directory as its first argument and opens the
    /// database afresh, so calls are independent. A write creates the
    /// directory; a read on a missing one is an error, never an empty list.
    ///
    /// Fallible calls answer `(value, err)` and never throw. Tasks are
    /// addressed by uuid. Each mutating call is one undo step; an empty
    /// `modify` changes table changes nothing and records no undo step.
    ///
    /// ```lua
    /// local task, err = nigiri.todo.add(dir, "ship the release", {
    ///   tags = { "work" }, due = "2026-12-31",
    /// })
    /// if not task then return nil, err end
    /// local tasks = nigiri.todo.list(dir, { status = "pending" })
    /// nigiri.todo.done(dir, task.uuid)
    /// nigiri.todo.undo(dir) -- back to pending
    /// ```
    "nigiri.todo" => pub(crate) fn create_todo_table(permissions: &PluginPermissions), DOCS [
        add(permissions), list(permissions), get(permissions), modify(permissions),
        done(permissions), delete(permissions), undo(permissions),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mlua::{Lua, Value};
    use test_case::test_case;

    use super::*;
    use crate::plugin_permissions::{Ceiling, OUTSIDE_CEILING, PluginPermissions};

    fn lua_with_todo(perms: PluginPermissions) -> Lua {
        let lua = Lua::new();
        let table = create_todo_table(&lua, &perms).unwrap();
        lua.globals().set("todo", table).unwrap();
        lua.globals().set("NIL", Value::NULL).unwrap();
        lua
    }

    fn tmp_dir() -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_str().unwrap().to_owned();
        (tmp, path)
    }

    #[tokio::test]
    async fn add_list_get_roundtrip() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let due = NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let source = format!(
            r#"
local task, err = todo.add({dir:?}, "ship the release", {{ tags = {{ "work", "urgent" }}, project = "nigiri", priority = "H", due = "2026-12-31" }})
assert(task, err)
assert(task.status == "pending")
assert(task.description == "ship the release")
assert(task.project == "nigiri")
assert(task.priority == "H")
assert(#task.tags == 2 and task.tags[1] == "urgent" and task.tags[2] == "work")
assert(task.due == {due}, ("due %s"):format(task.due))
assert(task.entry and task.modified)
assert(#task.annotations == 0 and #task.depends == 0)

local other, err = todo.add({dir:?}, "second", {{ due = {due} }})
assert(other, err)
assert(other.due == {due})

local tasks, err = todo.list({dir:?})
assert(tasks, err)
assert(#tasks == 2, "expected two tasks, got " .. #tasks)
assert(tasks[1].uuid < tasks[2].uuid, "list is sorted by uuid")

local got, err = todo.get({dir:?}, task.uuid)
assert(got, err)
assert(got.description == "ship the release" and got.due == task.due)

local pending, err = todo.list({dir:?}, {{ status = "pending" }})
assert(pending, err)
assert(#pending == 2)
"#,
            dir = dir,
            due = due,
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn modify_updates_and_undo_restores() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let source = format!(
            r#"
local task = assert(todo.add({dir:?}, "original", {{ tags = {{ "keep" }} }}))
task = assert(todo.modify({dir:?}, task.uuid, {{
    description = "changed",
    add_tags = {{ "extra" }},
    remove_tags = {{ "keep" }},
    priority = "M",
    due = "2026-12-31",
}}))
assert(task.description == "changed")
assert(task.priority == "M")
assert(#task.tags == 1 and task.tags[1] == "extra")
assert(task.due)

assert(todo.undo({dir:?}))
local undone, err = todo.get({dir:?}, task.uuid)
assert(undone, err)
assert(undone.description == "original")
assert(#undone.tags == 1 and undone.tags[1] == "keep")
assert(undone.priority == nil and undone.due == nil)

assert(todo.undo({dir:?}))
local tasks, err = todo.list({dir:?})
assert(tasks, err)
assert(#tasks == 0, "the second undo removes the add")

local ok, err = todo.undo({dir:?})
assert(ok == nil and err == {nothing:?}, tostring(err))
"#,
            dir = dir,
            nothing = NOTHING_TO_UNDO_ERR,
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn done_and_delete_set_status() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let source = format!(
            r#"
local a = assert(todo.add({dir:?}, "a"))
local b = assert(todo.add({dir:?}, "b"))
local done = assert(todo.done({dir:?}, a.uuid))
assert(done.status == "completed" and done["end"])
assert(todo.delete({dir:?}, b.uuid))
local deleted, err = todo.get({dir:?}, b.uuid)
assert(deleted, err)
assert(deleted.status == "deleted")

local pending = assert(todo.list({dir:?}, {{ status = "pending" }}))
assert(#pending == 0)
local completed = assert(todo.list({dir:?}, {{ status = "completed" }}))
assert(#completed == 1 and completed[1].uuid == a.uuid)

assert(todo.undo({dir:?}))
local restored, err = todo.get({dir:?}, b.uuid)
assert(restored, err)
assert(restored.status == "pending")
"#,
            dir = dir
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn modify_clears_a_date_with_the_nil_sentinel() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let due = NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let source = format!(
            r#"
local task = assert(todo.add({dir:?}, "t", {{ due = "2026-12-31" }}))
task = assert(todo.modify({dir:?}, task.uuid, {{ due = NIL }}))
assert(task.due == nil, ("got %s"):format(tostring(task.due)))
task = assert(todo.modify({dir:?}, task.uuid, {{}}))
assert(task.due == nil, "an empty changes table changes nothing")
assert(todo.undo({dir:?}))
task = assert(todo.get({dir:?}, task.uuid))
assert(task.due == {due}, ("got %s"):format(tostring(task.due)))
"#,
            dir = dir,
            due = due,
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn undo_with_nothing_to_undo() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let source = format!(
            r#"
local ok, err = todo.undo({dir:?})
assert(ok == nil and err == {msg:?}, tostring(err))
"#,
            dir = dir,
            msg = NOTHING_TO_UNDO_ERR
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn dates_parse_from_numbers_rfc3339_and_date_only() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let date_only = NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let rfc3339 = DateTime::parse_from_rfc3339("2026-12-31T12:34:56+02:00")
            .unwrap()
            .timestamp();
        let source = format!(
            r#"
local a = assert(todo.add({dir:?}, "a", {{ due = 1730000000 }}))
assert(a.due == 1730000000, ("got %s"):format(a.due))
local b = assert(todo.add({dir:?}, "b", {{ due = "2026-12-31" }}))
assert(b.due == {date_only}, ("got %s"):format(b.due))
local c = assert(todo.add({dir:?}, "c", {{ due = "2026-12-31T12:34:56+02:00" }}))
assert(c.due == {rfc3339}, ("got %s"):format(c.due))
local d, err = todo.add({dir:?}, "d", {{ due = 1.5 }})
assert(d == nil and err:find({date_err:?}, 1, true), tostring(err))
d, err = todo.add({dir:?}, "d", {{ due = 1e20 }})
assert(d == nil and err:find({date_err:?}, 1, true), tostring(err))
d, err = todo.add({dir:?}, "d", {{ due = -1e20 }})
assert(d == nil and err:find({date_err:?}, 1, true), tostring(err))
"#,
            dir = dir,
            date_only = date_only,
            rfc3339 = rfc3339,
            date_err = INVALID_DATE_ERR,
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn get_missing_task_errors() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let missing = Uuid::new_v4();
        let source = format!(
            r#"
assert(todo.add({dir:?}, "present"))
local task, err = todo.get({dir:?}, {missing:?})
assert(task == nil and err:find({not_found:?}, 1, true), tostring(err))
"#,
            dir = dir,
            missing = missing.to_string(),
            not_found = TASK_NOT_FOUND_ERR,
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn reads_on_a_missing_database_error_instead_of_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        let dir = missing.to_str().unwrap().to_owned();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let source = format!(
            r#"
local tasks, err = todo.list({dir:?})
assert(tasks == nil and err, "a read on a missing db must not answer an empty list")
local task, err = todo.get({dir:?}, "{uuid}")
assert(task == nil and err, "a read on a missing db must not answer nil")
"#,
            dir = dir,
            uuid = Uuid::new_v4(),
        );
        lua.load(source).exec_async().await.unwrap();
        assert!(!missing.exists(), "a read must not create the database");
    }

    #[tokio::test]
    async fn input_validation_errors() {
        let (_tmp, dir) = tmp_dir();
        let lua = lua_with_todo(PluginPermissions::trusted());
        let source = format!(
            r#"
local task, err = todo.add({dir:?}, "t", {{ tags = {{ "bad tag" }} }})
assert(task == nil and err:find("invalid tag", 1, true), tostring(err))
task, err = todo.add({dir:?}, "t", {{ status = "bogus" }})
assert(task == nil and err:find({status_err:?}, 1, true), tostring(err))
task, err = todo.add({dir:?}, "t", {{ depends = {{ "not-a-uuid" }} }})
assert(task == nil and err:find({uuid_err:?}, 1, true), tostring(err))
local got, err = todo.get({dir:?}, "not-a-uuid")
assert(got == nil and err:find({uuid_err:?}, 1, true), tostring(err))
task, err = todo.modify({dir:?}, "not-a-uuid", {{ description = "x" }})
assert(task == nil and err:find({uuid_err:?}, 1, true), tostring(err))
"#,
            dir = dir,
            status_err = INVALID_STATUS_ERR,
            uuid_err = INVALID_UUID_ERR,
        );
        lua.load(source).exec_async().await.unwrap();

        let error = lua
            .load(format!(
                r#"return todo.add({dir:?}, "t", {{ bogus = true }})"#,
                dir = dir
            ))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "got {error}");
    }

    #[test_case(r"todo.add(dir, 't')", "fs_write" ; "add_needs_fs_write")]
    #[test_case(r"todo.modify(dir, id, {})", "fs_read" ; "modify_needs_fs_read_and_fs_write")]
    #[test_case(r"todo.done(dir, id)", "fs_read" ; "done_needs_fs_read_and_fs_write")]
    #[test_case(r"todo.delete(dir, id)", "fs_write" ; "delete_needs_fs_write")]
    #[test_case(r"todo.undo(dir)", "fs_write" ; "undo_needs_fs_write")]
    #[test_case(r"todo.list(dir)", "fs_read" ; "list_needs_fs_read")]
    #[test_case(r"todo.get(dir, id)", "fs_read" ; "get_needs_fs_read")]
    #[tokio::test]
    async fn ungranted_permissions_throw(call: &str, perm: &str) {
        let lua = lua_with_todo(PluginPermissions::denied());
        lua.globals().set("dir", "/nonexistent-todo-dir").unwrap();
        lua.globals().set("id", Uuid::new_v4().to_string()).unwrap();
        let error = lua
            .load(format!("return {call}"))
            .eval_async::<Value>()
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("permission denied"), "got {text}");
        assert!(text.contains(perm), "got {text}");
    }

    #[tokio::test]
    async fn modify_and_done_need_read_permission_too() {
        let lua = lua_with_todo(PluginPermissions::from_approved(["fs_write"]));
        lua.globals().set("dir", "/nonexistent-todo-dir").unwrap();
        lua.globals().set("id", Uuid::new_v4().to_string()).unwrap();
        for call in ["todo.modify(dir, id, {})", "todo.done(dir, id)"] {
            let error = lua
                .load(format!("return {call}"))
                .eval_async::<Value>()
                .await
                .unwrap_err();
            let text = error.to_string();
            assert!(text.contains("permission denied"), "got {text}");
            assert!(text.contains("fs_read"), "got {text}");
        }
    }

    #[tokio::test]
    async fn ceiling_blocks_writes_but_allows_reads() {
        let owner: Arc<str> = Arc::from("todo_ceiling_test");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = Lua::new();
        let table = create_todo_table(&lua, &perms).unwrap();
        lua.globals().set("todo", table).unwrap();
        let (_tmp, dir) = tmp_dir();
        lua.load(format!(
            r#"
local task = assert(todo.add({dir:?}, "one"))
id = task.uuid
"#,
            dir = dir
        ))
        .exec_async()
        .await
        .unwrap();

        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read"]).owned_by(owner),
        ));
        lua.load(format!(
            r#"
local tasks = assert(todo.list({dir:?}))
assert(#tasks == 1)
"#,
            dir = dir
        ))
        .exec_async()
        .await
        .unwrap();
        for call in [
            format!(r#"todo.add({dir:?}, "two")"#, dir = dir),
            format!("todo.modify({dir:?}, id, {{}})", dir = dir),
            format!("todo.done({dir:?}, id)", dir = dir),
            format!("todo.delete({dir:?}, id)", dir = dir),
            format!("todo.undo({dir:?})", dir = dir),
        ] {
            let error = lua
                .load(format!("return {call}"))
                .eval_async::<Value>()
                .await
                .unwrap_err();
            assert!(error.to_string().contains(OUTSIDE_CEILING), "got {error}");
        }
    }
}
