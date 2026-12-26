use std::fs::{File, Metadata, OpenOptions as FsOpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection as SqliteConnection, ErrorCode, OpenFlags, params_from_iter};

use crate::error::DbError;
use crate::registry::{Backend, Connection, Interrupt, OpenOptions};
use crate::value::{QueryResult, Value, WriteResult};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MEMORY_TARGET: &str = ":memory:";
const PROGRESS_OPS: i32 = 1_000;

pub struct SqliteBackend;

impl Backend for SqliteBackend {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn open(&self, options: &OpenOptions) -> Result<Box<dyn Connection>, DbError> {
        let path = options.target.as_path();
        let mut connection = if path == Path::new(MEMORY_TARGET) {
            if options.read_only {
                return Err(DbError::InvalidOptions(
                    ":memory: cannot be opened read-only".to_owned(),
                ));
            }
            SqliteConnection::open_in_memory()?
        } else {
            self.open_file(path, options)?
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_cancel = Arc::clone(&cancel);
        connection.authorizer(Some(deny_attach))?;
        connection.progress_handler(
            PROGRESS_OPS,
            Some(move || progress_cancel.load(Ordering::Acquire)),
        )?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        Ok(Box::new(SqliteConnectionHandle { connection, cancel }))
    }
}

impl SqliteBackend {
    fn open_file(&self, path: &Path, options: &OpenOptions) -> Result<SqliteConnection, DbError> {
        let display = path.display().to_string();
        if options.create {
            if options.read_only {
                return Err(DbError::ReadOnlyCreate { path: display });
            }
            let created = create_new_file(path).map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => DbError::AlreadyExists {
                    path: display.clone(),
                },
                _ => DbError::Create(format!("{display}: {error}")),
            })?;
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let connection = match SqliteConnection::open_with_flags(path, flags) {
                Ok(connection) => connection,
                Err(error) => {
                    remove_created(path, &created);
                    return Err(DbError::Create(format!("{display}: {error}")));
                }
            };
            if !created_file_matches(path, &created) {
                drop(connection);
                return Err(DbError::Create(format!(
                    "{display}: file changed during creation"
                )));
            }
            return Ok(connection);
        }

        if !path.exists() {
            return Err(DbError::Missing { path: display });
        }
        let flags = if options.read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        SqliteConnection::open_with_flags(path, flags)
            .map_err(|error| DbError::Open(format!("{display}: {error}")))
    }
}

fn create_new_file(path: &Path) -> io::Result<File> {
    FsOpenOptions::new().write(true).create_new(true).open(path)
}

fn created_file_matches(path: &Path, created: &File) -> bool {
    let Ok(created) = created.metadata() else {
        return false;
    };
    let Ok(current) = std::fs::metadata(path) else {
        return false;
    };
    same_file(&created, &current)
}

#[cfg(unix)]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.len() == b.len()
        && a.modified().ok() == b.modified().ok()
        && a.created().ok() == b.created().ok()
}

fn remove_created(path: &Path, created: &File) {
    if !created_file_matches(path, created) {
        return;
    }
    if let Err(error) = std::fs::remove_file(path) {
        tracing::debug!(%error, path = %path.display(), "could not remove failed database file");
    }
}

fn deny_attach(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }
}

struct SqliteConnectionHandle {
    connection: SqliteConnection,
    cancel: Arc<AtomicBool>,
}

struct SqliteInterrupt(Arc<AtomicBool>);

impl Interrupt for SqliteInterrupt {
    fn interrupt(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn reset(&self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Connection for SqliteConnectionHandle {
    fn interruptor(&self) -> Option<Arc<dyn Interrupt>> {
        Some(Arc::new(SqliteInterrupt(Arc::clone(&self.cancel))))
    }

    fn select(&mut self, sql: &str, params: &[Value]) -> Result<QueryResult, DbError> {
        let mut statement = self.connection.prepare(sql).map_err(map_sqlite_error)?;
        if !statement.readonly() {
            return Err(DbError::NotReadOnly);
        }
        let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let bound: Vec<_> = params.iter().map(to_sql_value).collect();
        let mut rows = statement.query(params_from_iter(bound))?;
        let mut values = Vec::new();
        while let Some(row) = rows.next()? {
            let mut out = Vec::with_capacity(columns.len());
            for index in 0..columns.len() {
                out.push(from_sql_ref(row.get_ref(index)?));
            }
            values.push(out);
        }
        Ok(QueryResult {
            columns,
            rows: values,
        })
    }

    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<WriteResult, DbError> {
        let mut statement = self.connection.prepare(sql).map_err(map_sqlite_error)?;
        let bound: Vec<_> = params.iter().map(to_sql_value).collect();
        let rows_affected = statement.execute(params_from_iter(bound))?;
        drop(statement);
        Ok(WriteResult {
            rows_affected: rows_affected as u64,
            last_insert_rowid: self.connection.last_insert_rowid(),
        })
    }

    fn close(&mut self) -> Result<(), DbError> {
        let placeholder = SqliteConnection::open_in_memory()?;
        let connection = std::mem::replace(&mut self.connection, placeholder);
        match connection.close() {
            Ok(()) => Ok(()),
            Err((_, error)) => Err(DbError::Sqlite(error)),
        }
    }
}

fn map_sqlite_error(error: rusqlite::Error) -> DbError {
    match error {
        rusqlite::Error::MultipleStatement => DbError::MultipleStatements,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == ErrorCode::AuthorizationForStatementDenied =>
        {
            DbError::NotAllowed
        }
        other => DbError::Sqlite(other),
    }
}

fn to_sql_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Integer(value) => rusqlite::types::Value::Integer(*value),
        Value::Real(value) => rusqlite::types::Value::Real(*value),
        Value::Text(value) => rusqlite::types::Value::Text(value.clone()),
        Value::Blob(value) => rusqlite::types::Value::Blob(value.clone()),
    }
}

fn from_sql_ref(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::Integer(value),
        ValueRef::Real(value) => Value::Real(value),
        ValueRef::Text(bytes) => Value::Text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::handle::DbHandle;
    use crate::registry::Registry;

    fn memory() -> DbHandle {
        let registry = Registry::default();
        let options = OpenOptions {
            target: PathBuf::from(":memory:"),
            create: true,
            read_only: false,
        };
        let connection = registry.create(None, &options).unwrap();
        DbHandle::new(connection).unwrap()
    }

    fn temp_db(dir: &TempDir, name: &str) -> PathBuf {
        dir.path().join(name)
    }

    #[test]
    fn crud_roundtrip() {
        let handle = memory();
        handle
            .execute(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)",
                &[],
            )
            .unwrap();
        let inserted = handle
            .execute(
                "INSERT INTO items (name) VALUES (?)",
                &[Value::Text("a".into())],
            )
            .unwrap();
        assert_eq!(inserted.rows_affected, 1);
        assert_eq!(inserted.last_insert_rowid, 1);
        assert_eq!(
            handle
                .update(
                    "UPDATE items SET name = ? WHERE id = ?",
                    &[Value::Text("b".into()), Value::Integer(1)]
                )
                .unwrap(),
            1
        );
        let result = handle.select("SELECT id, name FROM items", &[]).unwrap();
        assert_eq!(result.columns, ["id", "name"]);
        assert_eq!(
            result.rows,
            [vec![Value::Integer(1), Value::Text("b".into())]]
        );
        assert_eq!(
            handle
                .delete("DELETE FROM items WHERE id = ?", &[Value::Integer(1)])
                .unwrap(),
            1
        );
        let empty = handle.select("SELECT * FROM items", &[]).unwrap();
        assert!(empty.rows.is_empty());
    }

    #[test]
    fn execute_runs_transactions() {
        let handle = memory();
        handle
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", &[])
            .unwrap();
        handle.execute("BEGIN", &[]).unwrap();
        handle
            .execute(
                "INSERT INTO t (v) VALUES (?)",
                &[Value::Text("rolled back".into())],
            )
            .unwrap();
        handle.execute("ROLLBACK", &[]).unwrap();
        let rolled_back = handle.select("SELECT COUNT(*) AS n FROM t", &[]).unwrap();
        assert_eq!(rolled_back.rows, [vec![Value::Integer(0)]]);

        handle.execute("BEGIN", &[]).unwrap();
        handle
            .execute(
                "INSERT INTO t (v) VALUES (?)",
                &[Value::Text("kept".into())],
            )
            .unwrap();
        handle.execute("COMMIT", &[]).unwrap();
        let kept = handle.select("SELECT COUNT(*) AS n FROM t", &[]).unwrap();
        assert_eq!(kept.rows, [vec![Value::Integer(1)]]);
    }

    #[test]
    fn params_nulls_and_blobs() {
        let handle = memory();
        handle
            .execute("CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB)", &[])
            .unwrap();
        handle
            .execute(
                "INSERT INTO t VALUES (?, ?, ?, ?)",
                &[
                    Value::Integer(7),
                    Value::Real(1.5),
                    Value::Text("hello".into()),
                    Value::Blob(vec![0, 1, 255]),
                ],
            )
            .unwrap();
        handle
            .execute("INSERT INTO t VALUES (?, ?, ?, ?)", &vec![Value::Null; 4])
            .unwrap();
        let result = handle
            .select("SELECT i, r, s, b FROM t ORDER BY rowid", &[])
            .unwrap();
        assert_eq!(
            result.rows[0],
            vec![
                Value::Integer(7),
                Value::Real(1.5),
                Value::Text("hello".into()),
                Value::Blob(vec![0, 1, 255]),
            ]
        );
        assert_eq!(result.rows[1], vec![Value::Null; 4]);
    }

    #[test]
    fn select_rejects_write_statement() {
        let handle = memory();
        handle.execute("CREATE TABLE t (id INTEGER)", &[]).unwrap();
        let error = handle.select("INSERT INTO t VALUES (1)", &[]).unwrap_err();
        assert!(matches!(error, DbError::NotReadOnly), "got {error}");
    }

    #[test]
    fn attach_and_detach_are_rejected() {
        let dir = TempDir::new().unwrap();
        let extra = temp_db(&dir, "extra.db");
        let handle = memory();
        for sql in [
            format!("ATTACH '{}' AS extra", extra.display()),
            "DETACH DATABASE extra".to_owned(),
        ] {
            let error = handle.select(&sql, &[]).unwrap_err();
            assert!(matches!(error, DbError::NotAllowed), "got {error}");
            let error = handle.execute(&sql, &[]).unwrap_err();
            assert!(matches!(error, DbError::NotAllowed), "got {error}");
        }
        assert!(!extra.exists());
    }

    #[test_case("SELECT 1; SELECT 2" ; "two_selects")]
    #[test_case("INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)" ; "two_inserts")]
    fn multiple_statements_rejected(sql: &str) {
        let handle = memory();
        handle.execute("CREATE TABLE t (id INTEGER)", &[]).unwrap();
        let error = handle.select(sql, &[]).unwrap_err();
        assert!(matches!(error, DbError::MultipleStatements), "got {error}");
    }

    #[test]
    fn create_rejects_existing_file_but_memory_always_creates() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "data.db");
        let options = OpenOptions {
            target: path.clone(),
            create: true,
            read_only: false,
        };
        let registry = Registry::default();
        drop(registry.create(None, &options).unwrap());
        let error = registry.create(None, &options).err().unwrap();
        assert!(
            matches!(error, DbError::AlreadyExists { .. }),
            "got {error}"
        );

        let memory_options = OpenOptions {
            target: PathBuf::from(":memory:"),
            create: true,
            read_only: false,
        };
        let first = registry.create(None, &memory_options).unwrap();
        let second = registry.create(None, &memory_options).unwrap();
        let first = DbHandle::new(first).unwrap();
        let second = DbHandle::new(second).unwrap();
        first
            .execute("CREATE TABLE only_first (id INTEGER)", &[])
            .unwrap();
        assert!(second.select("SELECT * FROM only_first", &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn created_file_identity_check_detects_replacement() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "data.db");
        let created = create_new_file(&path).unwrap();
        assert!(created_file_matches(&path, &created));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert!(!created_file_matches(&path, &created));
    }

    #[test]
    fn open_requires_existing_file() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "missing.db");
        let registry = Registry::default();
        let options = OpenOptions {
            target: path,
            create: false,
            read_only: false,
        };
        let error = registry.open(None, &options).err().unwrap();
        assert!(matches!(error, DbError::Missing { .. }), "got {error}");
    }

    #[test]
    fn read_only_open_rejects_writes() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "data.db");
        let registry = Registry::default();
        let create_options = OpenOptions {
            target: path.clone(),
            create: true,
            read_only: false,
        };
        let rw = DbHandle::new(registry.create(None, &create_options).unwrap()).unwrap();
        rw.execute("CREATE TABLE t (id INTEGER)", &[]).unwrap();
        rw.close().unwrap();

        let read_only_options = OpenOptions {
            target: path,
            create: false,
            read_only: true,
        };
        let ro = DbHandle::new(registry.open(None, &read_only_options).unwrap()).unwrap();
        assert!(ro.execute("INSERT INTO t VALUES (1)", &[]).is_err());
        assert!(ro.select("SELECT * FROM t", &[]).is_ok());
    }

    #[test]
    fn create_rejects_read_only() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "data.db");
        let registry = Registry::default();
        let options = OpenOptions {
            target: path,
            create: true,
            read_only: true,
        };
        let error = registry.create(None, &options).err().unwrap();
        assert!(
            matches!(error, DbError::ReadOnlyCreate { .. }),
            "got {error}"
        );
    }

    #[test]
    fn close_is_idempotent_at_the_connection_and_closed_after() {
        let handle = memory();
        handle.close().unwrap();
        assert!(handle.is_closed());
        assert!(matches!(
            handle.select("SELECT 1", &[]),
            Err(DbError::Closed)
        ));
        assert!(matches!(handle.close(), Err(DbError::Closed)));
    }

    #[test]
    fn file_database_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = temp_db(&dir, "persist.db");
        let registry = Registry::default();
        let options = OpenOptions {
            target: path.clone(),
            create: true,
            read_only: false,
        };
        let handle = DbHandle::new(registry.create(None, &options).unwrap()).unwrap();
        handle.execute("CREATE TABLE t (value TEXT)", &[]).unwrap();
        handle
            .execute("INSERT INTO t VALUES (?)", &[Value::Text("kept".into())])
            .unwrap();
        handle.close().unwrap();

        let open_options = OpenOptions {
            target: path,
            create: false,
            read_only: false,
        };
        let reopened = DbHandle::new(registry.open(None, &open_options).unwrap()).unwrap();
        let result = reopened.select("SELECT value FROM t", &[]).unwrap();
        assert_eq!(result.rows, [vec![Value::Text("kept".into())]]);
    }

    struct FakeBackend;

    impl Backend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn open(&self, _options: &OpenOptions) -> Result<Box<dyn Connection>, DbError> {
            Ok(Box::new(FakeConnection))
        }
    }

    struct FakeConnection;

    impl Connection for FakeConnection {
        fn select(&mut self, sql: &str, _params: &[Value]) -> Result<QueryResult, DbError> {
            Ok(QueryResult {
                columns: vec!["sql".into()],
                rows: vec![vec![Value::Text(sql.to_owned())]],
            })
        }

        fn execute(&mut self, _sql: &str, _params: &[Value]) -> Result<WriteResult, DbError> {
            Ok(WriteResult {
                rows_affected: 1,
                last_insert_rowid: 42,
            })
        }

        fn close(&mut self) -> Result<(), DbError> {
            Ok(())
        }
    }

    #[test]
    fn registry_selects_registered_backend() {
        let mut registry = Registry::new();
        registry.register(Arc::new(FakeBackend));
        assert_eq!(registry.names(), ["fake"]);
        let options = OpenOptions {
            target: PathBuf::from("unused"),
            create: false,
            read_only: false,
        };
        let connection = registry.open(Some("fake"), &options).unwrap();
        let handle = DbHandle::new(connection).unwrap();
        let result = handle.select("anything", &[]).unwrap();
        assert_eq!(result.rows, [vec![Value::Text("anything".into())]]);
        let written = handle.execute("write", &[]).unwrap();
        assert_eq!(written.rows_affected, 1);
        assert_eq!(written.last_insert_rowid, 42);
    }
}
