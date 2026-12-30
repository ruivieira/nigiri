+++
title = "Database"
weight = 27
[extra]
group = "Guides"
+++

# Database

Lua plugins can open databases and run SQL through `nigiri.db`. It exposes
raw SQL with positional parameters, and SQLite is the default backend compiled
into nigiri.

## Handles

`create(path)` creates a new database and fails when a file already exists at
`path`. `open(path)` opens an existing file and fails when it is missing.
`":memory:"` starts a fresh in-memory database on every call, for both
`create` and `open`.

A handle owns one connection on a worker thread, so calls from one handle run
one at a time. Operations from different handles can run concurrently.

```lua
local db, err = nigiri.db.create(":memory:")
if not db then return nil, err end

db:execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
local result, err = db:execute("INSERT INTO items (name) VALUES (?)", {"one"})
if not result then return nil, err end
print(result.last_insert_rowid)

local rows, err = db:select("SELECT id, name FROM items")
if not rows then return nil, err end
print(rows[1].id, rows[1].name)

db:close()
```

`close` releases the connection. A closed handle rejects later calls, and
calling `close` again returns a closed error. Dropping the last reference also
closes the connection on the worker thread.

## Operations

| Operation | Lua method | Returns |
|-----------|------------|---------|
| Query | `db:select(sql, params?)` | rows |
| Update | `db:update(sql, params?)` | affected row count |
| Delete | `db:delete(sql, params?)` | affected row count |
| Execute | `db:execute(sql, params?)` | write result |
| Close | `db:close()` | `(true, nil)` |

`update` and `delete` return the number of affected rows. `execute` runs
statements that return no rows, such as DDL, `INSERT`, and transaction
commands, and returns `{ rows_affected, last_insert_rowid }`.

Each call accepts one SQL statement. A second statement in the same string is
rejected. `select` accepts read-only statements only and rejects writes.

Failures are returned as `(nil, err)`.

Cancelling a Lua task or reaching its deadline interrupts the running SQL
statement. A write that committed before the interrupt stays committed, and the
caller never receives its result. Treat a cancelled or timed-out write as an
unknown outcome and read the state back before retrying.

## Parameters and values

Parameters are an optional 1-indexed array. Use `?` placeholders in the SQL.
Named parameters are not supported in this version.

| Plugin value | SQLite value |
|--------------|--------------|
| `nigiri.NIL` | `NULL` |
| boolean | `INTEGER` 1 or 0 |
| integer | `INTEGER` |
| number, float | `REAL` |
| string | `TEXT` |
| buffer | `BLOB` |

In Lua, use `nigiri.NIL` for SQL `NULL`: a plain `nil` ends the positional
array, so it cannot appear mid-list. Other parameter types are programmer
errors and raise a Lua error.

```lua
local blob = buffer.fromstring("\0\1")
db:execute("INSERT INTO t VALUES (?, ?, ?, ?, ?)", {1, "text", blob, nigiri.NIL, true})
```

`select` returns a 1-indexed array of row tables. A SQLite `NULL` becomes an
absent key (`row.name == nil`). Integers, reals, and text keep their native
types. A BLOB arrives as a Lua buffer. Duplicate column names overwrite
earlier columns in the same row, so alias them with `AS` when both are needed.

## Read-only handles

Lua opens a read-only handle with `nigiri.db.open(path, { read_only = true })`.
Writes on a read-only handle fail with a clear error and leave the file
unchanged.

`":memory:"` cannot be opened read-only, because a fresh in-memory database has
no schema to read.

## Backends

SQLite is named `"sqlite"` and is the default. Select another backend with
`{ backend = "name" }`. An unknown backend fails with an error listing the
available names.

Backends live in the Rust `nigiri-db` crate. A backend implements the `Backend`
trait (`name`, `open`) and returns a `Connection` (`select`, `execute`,
`close`). Register it in a `Registry` and pass that registry to the host with
`PluginHost::start_with_db`. Registering backends from Lua is not supported.

## Permissions

Lua plugin calls are gated by the usual plugin permissions:

| Call | Permission |
|------|------------|
| `nigiri.db.create` | `fs_write` |
| `nigiri.db.open` | `fs_read` |
| `Database:select` | `fs_read` |
| `Database:update`, `Database:delete`, `Database:execute` | `fs_write` |

Grant them in `plugin.toml`:

```toml
[permissions]
fs_read = true
fs_write = true
```

Method checks happen at call time, so an action ceiling applies as well.
`open` uses a native read-only connection for file databases whenever the plugin
or current action lacks `fs_write`, even if `read_only` is omitted.
