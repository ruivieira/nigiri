//! `nigiri.db`: database handles for plugins, backed by the host's backend
//! registry (SQLite by default).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mlua::{Lua, Result as LuaResult, Table, UserDataRef, Value as LuaValue};
use nigiri_db::{
    DbCall, DbError, DbHandle, OpenOptions, OperationGuard, Registry, Value as DbValue,
};
use nigiri_lua_macro::{lua_class, lua_fn, lua_table};
use tokio::task::spawn_blocking;

use crate::api::fs::make_absolute;
use crate::api::util::convert::{TableExt, reject_unknown_fields};
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::plugin_permissions::{Permission, PluginPermissions, PluginReach, require};

pub(crate) const READ_ONLY_ERR: &str = "database handle is read-only";
const MEMORY_TARGET: &str = ":memory:";
const BACKEND_FIELD: &str = "backend";
const READ_ONLY_FIELD: &str = "read_only";

fn is_memory(path: &Path) -> bool {
    path == Path::new(MEMORY_TARGET)
}

fn resolve_path(path: &str) -> Result<PathBuf, String> {
    if path == MEMORY_TARGET {
        return Ok(PathBuf::from(MEMORY_TARGET));
    }
    make_absolute(path)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DbError> + Send + 'static,
) -> Result<T, String> {
    spawn_blocking(work)
        .await
        .map_err(|error| format!("database worker failed: {error}"))?
        .map_err(|error| error.to_string())
}

async fn run_call<T: Send + 'static>(
    prepared: Result<(OperationGuard, DbCall<T>), DbError>,
) -> Result<T, String> {
    let (guard, call) = prepared.map_err(|error| error.to_string())?;
    let result = spawn_blocking(move || call.wait()).await;
    drop(guard);
    match result {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(error) => Err(format!("database worker failed: {error}")),
    }
}

fn parse_create_opts(opts: Option<&Table>) -> LuaResult<Option<String>> {
    let Some(opts) = opts else {
        return Ok(None);
    };
    reject_unknown_fields(opts, &[BACKEND_FIELD], "nigiri.db.create")?;
    opts.opt::<String>(BACKEND_FIELD)
}

fn parse_open_opts(opts: Option<&Table>) -> LuaResult<(Option<String>, bool)> {
    let Some(opts) = opts else {
        return Ok((None, false));
    };
    reject_unknown_fields(opts, &[BACKEND_FIELD, READ_ONLY_FIELD], "nigiri.db.open")?;
    let backend = opts.opt::<String>(BACKEND_FIELD)?;
    let read_only = opts.opt::<bool>(READ_ONLY_FIELD)?.unwrap_or(false);
    Ok((backend, read_only))
}

fn parse_params(params: Option<Table>) -> LuaResult<Vec<DbValue>> {
    let Some(params) = params else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for value in params.sequence_values::<LuaValue>() {
        out.push(to_db_value(value?)?);
    }
    Ok(out)
}

fn to_db_value(value: LuaValue) -> LuaResult<DbValue> {
    if value == LuaValue::NULL {
        return Ok(DbValue::Null);
    }
    match value {
        LuaValue::Nil => Ok(DbValue::Null),
        LuaValue::Boolean(value) => Ok(DbValue::Integer(i64::from(value))),
        LuaValue::Integer(value) => Ok(DbValue::Integer(value)),
        LuaValue::Number(value) => Ok(DbValue::Real(value)),
        LuaValue::String(value) => Ok(DbValue::Text(value.to_str()?.to_owned())),
        LuaValue::Buffer(value) => Ok(DbValue::Blob(value.to_vec())),
        other => Err(mlua::Error::runtime(format!(
            "nigiri.db: unsupported parameter type {}",
            other.type_name()
        ))),
    }
}

fn query_to_lua(lua: &Lua, columns: &[String], rows: &[Vec<DbValue>]) -> LuaResult<Table> {
    let out = lua.create_table()?;
    for (index, row) in rows.iter().enumerate() {
        let row_table = lua.create_table()?;
        for (column, value) in columns.iter().zip(row) {
            match value {
                DbValue::Null => row_table.set(column.as_str(), LuaValue::Nil)?,
                DbValue::Integer(value) => row_table.set(column.as_str(), *value)?,
                DbValue::Real(value) => row_table.set(column.as_str(), *value)?,
                DbValue::Text(value) => row_table.set(column.as_str(), value.as_str())?,
                DbValue::Blob(value) => {
                    row_table.set(column.as_str(), lua.create_buffer(value.as_slice())?)?
                }
            }
        }
        out.set(index + 1, row_table)?;
    }
    Ok(out)
}

/// Create a new database. Fails if a file already exists at {path}; `:memory:`
/// always starts a fresh in-memory database. Requires `fs_write`.
///
/// {opts} fields:
///   `backend` (string) Backend name, default `"sqlite"`.
///
/// @param path string File path, or `":memory:"`.
/// @param opts table? Options (see above).
/// @return (nigiri.db.Database?, string?) The handle, or nil plus an error string.
/// @example
/// local db, err = nigiri.db.create(":memory:")
/// if not db then return nil, err end
/// db:execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
/// local row = db:execute("INSERT INTO items (name) VALUES (?)", {"one"})
/// db:close()
#[lua_fn(guard = FsWrite)]
async fn create(
    _lua: Lua,
    #[ctx] reach: PluginReach,
    #[ctx] db: Arc<Registry>,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Database>> {
    let backend = parse_create_opts(opts.as_ref())?;
    let target = try_pair!(resolve_path(&path));
    let handle = try_pair!(
        blocking(move || {
            let options = OpenOptions {
                target,
                create: true,
                read_only: false,
            };
            let connection = db.create(backend.as_deref(), &options)?;
            DbHandle::new(connection)
        })
        .await
    );
    Ok((
        Some(Database {
            handle,
            perms: reach.permissions().clone(),
            read_only: false,
        }),
        None,
    ))
}

/// Open an existing database, or `":memory:"` for a fresh in-memory one.
/// Requires `fs_read`.
///
/// {opts} fields:
///   `backend` (string) Backend name, default `"sqlite"`.
///   `read_only` (boolean) Open read-only, refusing writes and returning an
///     error from write calls (default false). `":memory:"` cannot be opened
///     read-only.
///
/// @param path string File path, or `":memory:"`.
/// @param opts table? Options (see above).
/// @return (nigiri.db.Database?, string?) The handle, or nil plus an error string.
/// @example
/// local db, err = nigiri.db.open(path, { read_only = true })
/// if not db then return nil, err end
/// local rows = db:select("SELECT * FROM items")
#[lua_fn(guard = FsRead)]
async fn open(
    lua: Lua,
    #[ctx] reach: PluginReach,
    #[ctx] db: Arc<Registry>,
    path: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Database>> {
    let (backend, requested_read_only) = parse_open_opts(opts.as_ref())?;
    let target = try_pair!(resolve_path(&path));
    let may_write = reach.now(&lua).is_allowed(Permission::FsWrite);
    let read_only = requested_read_only || (!is_memory(&target) && !may_write);
    let handle = try_pair!(
        blocking(move || {
            let options = OpenOptions {
                target,
                create: false,
                read_only,
            };
            let connection = db.open(backend.as_deref(), &options)?;
            DbHandle::new(connection)
        })
        .await
    );
    Ok((
        Some(Database {
            handle,
            perms: reach.permissions().clone(),
            read_only,
        }),
        None,
    ))
}

/// Close the handle and release its connection. Calling it again answers
/// `nil` plus a closed error. Closing a handle that is already closed is
/// harmless.
///
/// @return (true?, string?) `true`, or nil plus an error string.
/// @example
/// local ok, err = db:close()
#[lua_fn]
async fn close(_lua: Lua, this: UserDataRef<Database>) -> LuaResult<Pair<bool>> {
    let handle = this.handle.clone();
    drop(this);
    match blocking(move || handle.close()).await {
        Ok(()) => Ok((Some(true), None)),
        Err(error) => Ok(err_pair(error)),
    }
}

/// Run a read-only SQL query with optional positional params, returning the
/// rows as a 1-indexed array of tables keyed by column name. Requires
/// `fs_read`.
///
/// SQLite NULL becomes an absent key (`nil`). Integers, reals and text arrive
/// as Lua numbers and strings, and BLOBs as a Lua buffer. Duplicate column
/// names overwrite each other, so alias them with `AS` when both are needed.
/// A single statement is allowed, and write statements are rejected.
///
/// @param sql string One read-only SQL statement.
/// @param params table? Positional params, 1-indexed. `nigiri.NIL` is SQL NULL (a plain `nil` ends the list), booleans become 1/0, and strings or buffers bind text or BLOB.
/// @return (table?, string?) Rows, or nil plus an error string.
/// @example
/// local rows, err = db:select("SELECT id, name FROM items WHERE id = ?", {1})
/// if not rows then return nil, err end
/// print(rows[1].name)
#[lua_fn]
async fn select(
    lua: Lua,
    this: UserDataRef<Database>,
    sql: String,
    params: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, &this.perms, Permission::FsRead)?;
    let params = parse_params(params)?;
    let handle = this.handle.clone();
    drop(this);
    let result = try_pair!(run_call(handle.prepare_select(&sql, &params)).await);
    Ok((
        Some(query_to_lua(&lua, &result.columns, &result.rows)?),
        None,
    ))
}

/// Run a write statement and return the number of affected rows. Requires
/// `fs_write`. Fails on a read-only handle.
///
/// @param sql string One SQL statement such as `UPDATE`.
/// @param params table? Positional params, 1-indexed. Use `nigiri.NIL` for SQL NULL.
/// @return (integer?, string?) Affected rows, or nil plus an error string.
/// @example
/// local changes, err = db:update("UPDATE items SET name = ? WHERE id = ?", {"new", 1})
#[lua_fn]
async fn update(
    lua: Lua,
    this: UserDataRef<Database>,
    sql: String,
    params: Option<Table>,
) -> LuaResult<Pair<u64>> {
    require(&lua, &this.perms, Permission::FsWrite)?;
    if this.read_only {
        return Ok(err_pair(READ_ONLY_ERR));
    }
    let params = parse_params(params)?;
    let handle = this.handle.clone();
    drop(this);
    let changed = try_pair!(run_call(handle.prepare_execute(&sql, &params)).await).rows_affected;
    Ok((Some(changed), None))
}

/// Run a delete statement and return the number of affected rows. Requires
/// `fs_write`. Fails on a read-only handle.
///
/// @param sql string One SQL statement such as `DELETE`.
/// @param params table? Positional params, 1-indexed. Use `nigiri.NIL` for SQL NULL.
/// @return (integer?, string?) Affected rows, or nil plus an error string.
/// @example
/// local changes, err = db:delete("DELETE FROM items WHERE id = ?", {1})
#[lua_fn]
async fn delete(
    lua: Lua,
    this: UserDataRef<Database>,
    sql: String,
    params: Option<Table>,
) -> LuaResult<Pair<u64>> {
    require(&lua, &this.perms, Permission::FsWrite)?;
    if this.read_only {
        return Ok(err_pair(READ_ONLY_ERR));
    }
    let params = parse_params(params)?;
    let handle = this.handle.clone();
    drop(this);
    let changed = try_pair!(run_call(handle.prepare_execute(&sql, &params)).await).rows_affected;
    Ok((Some(changed), None))
}

/// Run a write or DDL statement, such as `CREATE TABLE`, `INSERT` or a
/// transaction command, returning affected rows and the last insert rowid.
/// Requires `fs_write`. Fails on a read-only handle.
///
/// @param sql string One SQL statement that returns no rows.
/// @param params table? Positional params, 1-indexed. Use `nigiri.NIL` for SQL NULL.
/// @return (table?, string?) `{ rows_affected, last_insert_rowid }`, or nil plus an error string.
/// @example
/// local result, err = db:execute("INSERT INTO items (name) VALUES (?)", {"one"})
/// if result then print(result.last_insert_rowid) end
#[lua_fn]
async fn execute(
    lua: Lua,
    this: UserDataRef<Database>,
    sql: String,
    params: Option<Table>,
) -> LuaResult<Pair<Table>> {
    require(&lua, &this.perms, Permission::FsWrite)?;
    if this.read_only {
        return Ok(err_pair(READ_ONLY_ERR));
    }
    let params = parse_params(params)?;
    let handle = this.handle.clone();
    drop(this);
    let result = try_pair!(run_call(handle.prepare_execute(&sql, &params)).await);
    let table = lua.create_table()?;
    table.set("rows_affected", result.rows_affected)?;
    table.set("last_insert_rowid", result.last_insert_rowid)?;
    Ok((Some(table), None))
}

pub(crate) struct Database {
    handle: DbHandle,
    perms: PluginPermissions,
    read_only: bool,
}

lua_class! {
    /// A database handle returned by `nigiri.db.create` or `nigiri.db.open`.
    ///
    /// Methods serialize on a per-handle worker thread. Call `:close()` when
    /// finished; dropping the handle also closes it when garbage collected.
    /// Cancelling a call interrupts the running statement but cannot undo a
    /// write that committed first, so a cancelled write has an unknown outcome.
    "nigiri.db.Database" => Database, DATABASE_DOCS [close, select, update, delete, execute]
}

lua_table! {
    /// SQL databases for plugins. SQLite is the default backend; pass
    /// `backend = "sqlite"` explicitly or name another registered backend.
    ///
    /// ```lua
    /// local db, err = nigiri.db.create(":memory:")
    /// if not db then return nil, err end
    /// db:execute("CREATE TABLE t (v TEXT)")
    /// db:execute("INSERT INTO t VALUES (?)", {"hello"})
    /// local rows = db:select("SELECT v FROM t")
    /// db:close()
    /// ```
    "nigiri.db" => pub(crate) fn create_db_table(
        permissions: &PluginPermissions,
        reach: PluginReach,
        db: Arc<Registry>,
    ), DOCS [
        create(permissions, reach, db),
        open(permissions, reach, db),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mlua::{Lua, Value};
    use nigiri_db::{DbHandle, OpenOptions, Registry};
    use test_case::test_case;

    use super::*;
    use crate::plugin_permissions::{Ceiling, OUTSIDE_CEILING};

    fn lua_with_db(perms: PluginPermissions) -> Lua {
        let lua = Lua::new();
        let registry = Arc::new(Registry::default());
        let table =
            create_db_table(&lua, &perms, PluginReach::new(perms.clone()), registry).unwrap();
        lua.globals().set("db", table).unwrap();
        lua.globals().set("NIL", Value::NULL).unwrap();
        lua
    }

    #[tokio::test]
    async fn memory_crud_roundtrip() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db, err = db.create(":memory:")
assert(db, err)
local result, err = db:execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
assert(result, err)
result, err = db:execute("INSERT INTO items (name) VALUES (?)", {"one"})
assert(result, err)
assert(result.rows_affected == 1 and result.last_insert_rowid == 1)
local rows, err = db:select("SELECT id, name FROM items")
assert(rows, err)
assert(#rows == 1 and rows[1].id == 1 and rows[1].name == "one")
local changed, err = db:update("UPDATE items SET name = ? WHERE id = ?", {"two", 1})
assert(changed == 1, err)
changed, err = db:delete("DELETE FROM items WHERE id = ?", {1})
assert(changed == 1, err)
local ok, err = db:close()
assert(ok, err)
"#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn file_database_and_existence_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data.db");
        let path = path.to_str().unwrap();
        let lua = lua_with_db(PluginPermissions::trusted());
        let source = format!(
            r#"
local path = {path:?}
local conn, err = db.create(path)
assert(conn, err)
local result, err = conn:execute("CREATE TABLE t (v TEXT)")
assert(result, err)
result, err = conn:execute("INSERT INTO t VALUES (?)", {{"kept"}})
assert(result, err)
assert(conn:close())

local again, err = db.create(path)
assert(again == nil and err:find("already exists"), tostring(err))

local opened, err = db.open(path)
assert(opened, err)
local rows, err = opened:select("SELECT v FROM t")
assert(rows, err)
assert(rows[1].v == "kept")
assert(opened:close())

local missing, err = db.open(path .. ".missing")
assert(missing == nil and err:find("does not exist"), tostring(err))
"#,
            path = path
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn params_nulls_blobs_and_booleans() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db = assert(db.create(":memory:"))
local result = assert(db:execute("CREATE TABLE t (id INTEGER, s TEXT, b BLOB, n INTEGER, flag INTEGER)"))
local blob = buffer.fromstring("bin")
result = assert(db:execute("INSERT INTO t VALUES (?, ?, ?, ?, ?)", {1, "x", blob, NIL, true}))
local rows = assert(db:select("SELECT id, s, b, n, flag FROM t"))
assert(#rows == 1)
assert(rows[1].id == 1 and rows[1].s == "x" and rows[1].n == nil and rows[1].flag == 1)
assert(buffer.tostring(rows[1].b) == "bin")
local only_null = assert(db:select("SELECT NULL AS missing"))
assert(next(only_null[1]) == nil)
"#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn duplicate_null_column_clears_earlier_value() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db = assert(db.create(":memory:"))
local rows = assert(db:select("SELECT 1 AS v, NULL AS v"))
assert(next(rows[1]) == nil, "NULL should clear the earlier value")
rows = assert(db:select("SELECT NULL AS v, 1 AS v"))
assert(rows[1].v == 1)
"#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unsupported_param_type_throws() {
        let lua = lua_with_db(PluginPermissions::trusted());
        let error = lua
            .load(
                r#"
local db = assert(db.create(":memory:"))
db:execute("CREATE TABLE t (v INTEGER)")
db:execute("INSERT INTO t VALUES (?)", {{nested = 1}})
"#,
            )
            .exec_async()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("unsupported parameter"),
            "got {error}"
        );
    }

    #[tokio::test]
    async fn close_and_closed_errors() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db = assert(db.create(":memory:"))
local ok, err = db:close()
assert(ok, err)
local rows, err = db:select("SELECT 1")
assert(rows == nil and err:find("closed"), tostring(err))
ok, err = db:close()
assert(ok == nil and err:find("closed"), tostring(err))
"#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn open_without_write_grant_uses_a_read_only_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("existing.db");
        let registry = Arc::new(Registry::default());
        registry
            .create(
                None,
                &OpenOptions {
                    target: path.clone(),
                    create: true,
                    read_only: false,
                },
            )
            .unwrap();
        let path = path.to_str().unwrap().to_owned();
        let lua = Lua::new();
        let perms = PluginPermissions::from_approved(["fs_read"]);
        let (database, error) = open(
            lua.clone(),
            PluginReach::new(perms),
            Arc::clone(&registry),
            path.clone(),
            None,
        )
        .await
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        assert!(database.unwrap().read_only);

        let perms = PluginPermissions::from_approved(["fs_read", "fs_write"]);
        let (database, error) = open(lua, PluginReach::new(perms), registry, path, None)
            .await
            .unwrap();
        assert!(error.is_none(), "{error:?}");
        assert!(!database.unwrap().read_only);
    }

    #[tokio::test]
    async fn read_only_handle_rejects_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("readonly.db");
        let registry = Registry::default();
        let handle = DbHandle::new(
            registry
                .create(
                    None,
                    &OpenOptions {
                        target: path.clone(),
                        create: true,
                        read_only: false,
                    },
                )
                .unwrap(),
        )
        .unwrap();
        handle.execute("CREATE TABLE t (v INTEGER)", &[]).unwrap();
        handle
            .execute("INSERT INTO t VALUES (?)", &[DbValue::Integer(1)])
            .unwrap();
        handle.close().unwrap();

        let lua = lua_with_db(PluginPermissions::trusted());
        let source = format!(
            r#"
local db, err = db.open({path:?}, {{ read_only = true }})
assert(db, err)
local rows, err = db:select("SELECT v FROM t")
assert(rows, err)
local changed, err = db:update("UPDATE t SET v = 2", nil)
assert(changed == nil and err == {read_only:?}, tostring(err))
changed, err = db:delete("DELETE FROM t", nil)
assert(changed == nil and err == {read_only:?}, tostring(err))
local result, err = db:execute("INSERT INTO t VALUES (2)", nil)
assert(result == nil and err == {read_only:?}, tostring(err))
"#,
            path = path.to_str().unwrap(),
            read_only = READ_ONLY_ERR
        );
        lua.load(source).exec_async().await.unwrap();
    }

    #[tokio::test]
    async fn unknown_backend_and_option_fields() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db, err = db.create(":memory:", { backend = "nope" })
assert(db == nil and err:find("nope") and err:find("sqlite"), tostring(err))
"#,
        )
        .exec_async()
        .await
        .unwrap();
        let error = lua
            .load(r#"db.create(":memory:", { bogus = true })"#)
            .eval_async::<()>()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "got {error}");
    }

    #[tokio::test]
    async fn single_statement_and_read_only_select() {
        let lua = lua_with_db(PluginPermissions::trusted());
        lua.load(
            r#"
local db = assert(db.create(":memory:"))
assert(db:execute("CREATE TABLE t (v INTEGER)"))
local rows, err = db:select("SELECT 1; SELECT 2")
assert(rows == nil and err:find("single SQL statement"), tostring(err))
rows, err = db:select("INSERT INTO t VALUES (1)")
assert(rows == nil and err:find("read%-only"), tostring(err))
"#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fs_read_only_permissions_open_and_select_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("readperm.db");
        let registry = Registry::default();
        let handle = DbHandle::new(
            registry
                .create(
                    None,
                    &OpenOptions {
                        target: path.clone(),
                        create: true,
                        read_only: false,
                    },
                )
                .unwrap(),
        )
        .unwrap();
        handle.execute("CREATE TABLE t (v INTEGER)", &[]).unwrap();
        handle
            .execute("INSERT INTO t VALUES (?)", &[DbValue::Integer(1)])
            .unwrap();
        handle.close().unwrap();

        let perms = PluginPermissions::from_approved(["fs_read"]);
        let lua = lua_with_db(perms);
        let source = format!(
            r#"
local db, err = db.open({path:?}, {{ read_only = true }})
assert(db, err)
local rows, err = db:select("SELECT v FROM t")
assert(rows and rows[1].v == 1, err)
"#,
            path = path.to_str().unwrap()
        );
        lua.load(source).exec_async().await.unwrap();

        for statement in [
            r#"db:update("UPDATE t SET v = 2", nil)"#,
            r#"db:delete("DELETE FROM t", nil)"#,
            r#"db:execute("INSERT INTO t VALUES (2)", nil)"#,
        ] {
            let script = format!(
                r#"
local db = assert(db.open({path:?}, {{ read_only = true }}))
{statement}
"#,
                path = path.to_str().unwrap()
            );
            let error = lua.load(script).exec_async().await.unwrap_err();
            assert!(error.to_string().contains("fs_write"), "got {error}");
        }
    }

    #[tokio::test]
    async fn attach_and_detach_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let extra = tmp.path().join("extra.db");
        let path = extra.to_str().unwrap().to_owned();
        let read_lua = lua_with_db(PluginPermissions::from_approved(["fs_read"]));
        let source = format!(
            r#"
local conn = assert(db.open(":memory:"))
local rows, err = conn:select([[ATTACH {path:?} AS extra]])
assert(rows == nil and err:find("not allowed"), tostring(err))
"#,
            path = path
        );
        read_lua.load(source).exec_async().await.unwrap();

        let write_lua = lua_with_db(PluginPermissions::from_approved(["fs_write"]));
        let source = format!(
            r#"
local conn = assert(db.create(":memory:"))
for _, sql in ipairs({{[[ATTACH {path:?} AS extra]], "DETACH DATABASE extra"}}) do
    local result, err = conn:execute(sql)
    assert(result == nil and err:find("not allowed"), tostring(err))
end
"#,
            path = path
        );
        write_lua.load(source).exec_async().await.unwrap();
        assert!(!extra.exists());
    }

    #[tokio::test]
    async fn fs_write_only_permissions_create_and_write_only() {
        let lua = lua_with_db(PluginPermissions::from_approved(["fs_write"]));
        lua.load(
            r#"
local db, err = db.create(":memory:")
assert(db, err)
local result, err = db:execute("CREATE TABLE t (v INTEGER)")
assert(result, err)
result, err = db:execute("INSERT INTO t VALUES (1)")
assert(result, err)
assert(db:update("UPDATE t SET v = 2", nil) == 1)
assert(db:delete("DELETE FROM t", nil) == 1)
"#,
        )
        .exec_async()
        .await
        .unwrap();
        let error = lua
            .load(
                r#"
local db = assert(db.create(":memory:"))
db:select("SELECT 1")
"#,
            )
            .exec_async()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("fs_read"), "got {error}");
    }

    #[tokio::test]
    async fn ceiling_blocks_writes_but_allows_reads() {
        let owner: Arc<str> = Arc::from("ceiling_test");
        let perms = PluginPermissions::trusted().owned_by(Arc::clone(&owner));
        let lua = Lua::new();
        let registry = Arc::new(Registry::default());
        let table =
            create_db_table(&lua, &perms, PluginReach::new(perms.clone()), registry).unwrap();
        lua.globals().set("db", table).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ceiling.db");
        let path = path.to_str().unwrap();
        lua.load(format!(
            r#"
local conn = assert(db.create({path:?}))
assert(conn:execute("CREATE TABLE t (v INTEGER)"))
assert(conn:execute("INSERT INTO t VALUES (1)"))
assert(conn:close())
"#
        ))
        .exec_async()
        .await
        .unwrap();

        lua.set_app_data(Ceiling(
            PluginPermissions::from_approved(["fs_read"]).owned_by(owner),
        ));
        let error = lua
            .load(r#"db.create(":memory:")"#)
            .exec_async()
            .await
            .unwrap_err();
        assert!(error.to_string().contains(OUTSIDE_CEILING), "got {error}");

        lua.load(format!(
            r#"
local conn = assert(db.open({path:?}, {{ read_only = true }}))
local rows = assert(conn:select("SELECT v FROM t"))
assert(rows[1].v == 1)
"#
        ))
        .exec_async()
        .await
        .unwrap();
        let error = lua
            .load(format!(
                r#"
local conn = assert(db.open({path:?}, {{ read_only = true }}))
conn:update("UPDATE t SET v = 2")
"#
            ))
            .exec_async()
            .await
            .unwrap_err();
        assert!(error.to_string().contains(OUTSIDE_CEILING), "got {error}");
    }

    #[test_case("denied" ; "denied")]
    #[tokio::test]
    async fn denied_permissions_block_create_and_open(perm: &str) {
        let perms = match perm {
            "denied" => PluginPermissions::denied(),
            _ => unreachable!(),
        };
        let lua = lua_with_db(perms);
        for statement in [r#"db.create(":memory:")"#, r#"db.open(":memory:")"#] {
            let error = lua
                .load(format!("return {statement}"))
                .eval_async::<Value>()
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("permission denied"),
                "got {error}"
            );
        }
    }
}
