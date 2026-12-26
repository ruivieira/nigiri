+++
title = "Database"
weight = 27
[extra]
group = "Guides"
+++

# Database

Lua and Python plugins can open databases and run SQL through `nigiri.db` and
`nigiri.api.db`. Both expose raw SQL with positional parameters, and SQLite is
the default backend compiled into nigiri.

## Handles

`create(path)` creates a new database and fails when a file already exists at
`path`. `open(path)` opens an existing file and fails when it is missing.
`":memory:"` starts a fresh in-memory database on every call, for both
`create` and `open`.

A handle owns one connection on a worker thread, so calls from one handle run
one at a time. Operations from different handles can run concurrently.

Lua:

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

Python:

```python
from nigiri.api import db

conn = db.create(":memory:")
conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
result = conn.execute("INSERT INTO items (name) VALUES (?)", ["one"])
print(result["last_insert_rowid"])
rows = conn.select("SELECT id, name FROM items")
print(rows[0]["id"], rows[0]["name"])
conn.close()
```

`close` releases the connection. A closed handle rejects later calls, and
calling `close` again returns a closed error. Dropping the last reference also
closes the connection on the worker thread. Python handles can be used as
context managers, which close on exit.

## Operations

| Operation | Lua method | Python method | Returns |
|-----------|------------|---------------|---------|
| Query | `db:select(sql, params?)` | `conn.select(sql, params=None)` | rows |
| Update | `db:update(sql, params?)` | `conn.update(sql, params=None)` | affected row count |
| Delete | `db:delete(sql, params?)` | `conn.delete(sql, params=None)` | affected row count |
| Execute | `db:execute(sql, params?)` | `conn.execute(sql, params=None)` | write result |
| Close | `db:close()` | `conn.close()` | Lua: `(true, nil)`; Python: `None` |

`update` and `delete` return the number of affected rows. `execute` runs
statements that return no rows, such as DDL, `INSERT`, and transaction
commands, and returns `{ rows_affected, last_insert_rowid }` in Lua or
`{"rows_affected": ..., "last_insert_rowid": ...}` in Python.

Each call accepts one SQL statement. A second statement in the same string is
rejected. `select` accepts read-only statements only and rejects writes.

Failures are returned as `(nil, err)` in Lua and raised as
`nigiri.api.db.DatabaseError` in Python.

Cancelling a Lua task or reaching its deadline interrupts the running SQL
statement. A write that committed before the interrupt stays committed, and the
caller never receives its result. Treat a cancelled or timed-out write as an
unknown outcome and read the state back before retrying.

## Parameters and values

Parameters are an optional 1-indexed array in Lua and a sequence in Python. Use
`?` placeholders in the SQL. Named parameters are not supported in this
version.

| Plugin value | SQLite value |
|--------------|--------------|
| `nigiri.NIL`, `None` | `NULL` |
| boolean | `INTEGER` 1 or 0 |
| integer | `INTEGER` |
| number, float | `REAL` |
| string, str | `TEXT` |
| buffer, bytes, bytearray | `BLOB` |

In Lua, use `nigiri.NIL` for SQL `NULL`: a plain `nil` ends the positional
array, so it cannot appear mid-list. Other parameter types are programmer
errors: Lua raises an error and Python raises `TypeError`.

```lua
local blob = buffer.fromstring("\0\1")
db:execute("INSERT INTO t VALUES (?, ?, ?, ?, ?)", {1, "text", blob, nigiri.NIL, true})
```

Python:

```python
conn.execute("INSERT INTO t VALUES (?, ?, ?, ?, ?)", [1, "text", b"\0\1", None, True])
```

`select` returns a 1-indexed array of row tables in Lua and a list of dicts in
Python. A SQLite `NULL` becomes an absent key in Lua (`row.name == nil`) and
`None` in Python. Integers, reals, and text keep their native types. A BLOB
arrives as a Lua buffer or Python `bytes`. Duplicate column names overwrite
earlier columns in the same row, so alias them with `AS` when both are needed.

## Read-only handles

Lua opens a read-only handle with `nigiri.db.open(path, { read_only = true })`.
Python uses `db.open(path, read_only=True)`. Writes on a read-only handle fail
with a clear error and leave the file unchanged.

`":memory:"` cannot be opened read-only, because a fresh in-memory database has
no schema to read.

## Backends

SQLite is named `"sqlite"` and is the default. Select another backend with
`{ backend = "name" }` in Lua or `backend="name"` in Python. An unknown backend
fails with an error listing the available names.

Backends live in the Rust `nigiri-db` crate. A backend implements the `Backend`
trait (`name`, `open`) and returns a `Connection` (`select`, `execute`,
`close`). Register it in a `Registry` and pass that registry to the host with
`PluginHost::start_with_db` for Lua or `PythonHost::with_db` for Python. Both
languages share the host registry. Python uses one database registry per
process, so constructing a host with a different registry is an error.
Registering backends from Lua or Python is not supported.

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

Python plugins run in process and already have full filesystem access, so
`nigiri.api.db` adds no separate permission gate.
