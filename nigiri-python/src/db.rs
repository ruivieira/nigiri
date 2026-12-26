use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use nigiri_db::{DbError, DbHandle, OpenOptions, Registry, Value as DbValue};
use pyo3::exceptions::{PyException, PyRuntimeError, PyTypeError};
use pyo3::types::{
    PyAnyMethods, PyBool, PyBoolMethods, PyByteArray, PyByteArrayMethods, PyBytes, PyBytesMethods,
    PyDict, PyDictMethods, PyFloat, PyInt, PyList, PyListMethods, PyModule, PyModuleMethods,
    PySequence, PyString, PyStringMethods, PyTypeMethods,
};
use pyo3::{
    Bound, PyAny, PyResult, Python, create_exception, pyclass, pyfunction, pymethods,
    wrap_pyfunction,
};

const MEMORY_TARGET: &str = ":memory:";
const DEFAULT_BACKEND: &str = "sqlite";
const READ_ONLY_ERR: &str = "database handle is read-only";

static DB_REGISTRY: LazyLock<RwLock<Option<Arc<Registry>>>> = LazyLock::new(|| RwLock::new(None));

create_exception!(
    nigiri_api_db,
    DatabaseError,
    PyException,
    "A database operation failed."
);

pub(crate) fn set_registry(db: Arc<Registry>) -> Result<(), String> {
    let mut slot = DB_REGISTRY.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = slot.as_ref() {
        if Arc::ptr_eq(existing, &db) {
            return Ok(());
        }
        return Err("python database module already uses a different registry".to_owned());
    }
    *slot = Some(db);
    Ok(())
}

fn registry() -> PyResult<Arc<Registry>> {
    DB_REGISTRY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or_else(|| PyRuntimeError::new_err("nigiri.api.db is not initialized"))
}

fn db_error(error: DbError) -> pyo3::PyErr {
    DatabaseError::new_err(error.to_string())
}

fn resolve_path(path: &str) -> PyResult<PathBuf> {
    if path == MEMORY_TARGET {
        return Ok(PathBuf::from(MEMORY_TARGET));
    }
    let expanded = nigiri_storage::paths::expand_tilde(Path::new(path));
    if expanded.is_absolute() {
        return Ok(expanded);
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&expanded))
        .map_err(|error| DatabaseError::new_err(format!("cannot resolve cwd: {error}")))
}

fn py_to_db_value(value: &Bound<'_, PyAny>) -> PyResult<DbValue> {
    if value.is_none() {
        return Ok(DbValue::Null);
    }
    if let Ok(flag) = value.cast::<PyBool>() {
        return Ok(DbValue::Integer(if flag.is_true() { 1 } else { 0 }));
    }
    if let Ok(int) = value.cast::<PyInt>() {
        return Ok(DbValue::Integer(int.extract::<i64>()?));
    }
    if let Ok(float) = value.cast::<PyFloat>() {
        return Ok(DbValue::Real(float.extract::<f64>()?));
    }
    if let Ok(text) = value.cast::<PyString>() {
        return Ok(DbValue::Text(text.to_str()?.to_owned()));
    }
    if let Ok(bytes) = value.cast::<PyBytes>() {
        return Ok(DbValue::Blob(bytes.as_bytes().to_vec()));
    }
    if let Ok(bytes) = value.cast::<PyByteArray>() {
        return Ok(DbValue::Blob(bytes.to_vec()));
    }
    Err(PyTypeError::new_err(format!(
        "unsupported parameter type: {}",
        value.get_type().name()?
    )))
}

fn py_params(params: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<DbValue>> {
    let Some(params) = params else {
        return Ok(Vec::new());
    };
    if params.is_none() {
        return Ok(Vec::new());
    }
    if params.is_instance_of::<PyString>()
        || params.is_instance_of::<PyBytes>()
        || params.is_instance_of::<PyByteArray>()
    {
        return Err(PyTypeError::new_err(
            "params must be a sequence of values, not a string or bytes",
        ));
    }
    let sequence = params
        .cast::<PySequence>()
        .map_err(|_| PyTypeError::new_err("params must be a sequence of values"))?;
    let mut out = Vec::new();
    for item in sequence.try_iter()? {
        out.push(py_to_db_value(&item?)?);
    }
    Ok(out)
}

fn set_row_value(
    py: Python<'_>,
    dict: &Bound<'_, PyDict>,
    key: &str,
    value: &DbValue,
) -> PyResult<()> {
    match value {
        DbValue::Null => dict.set_item(key, py.None())?,
        DbValue::Integer(value) => dict.set_item(key, *value)?,
        DbValue::Real(value) => dict.set_item(key, *value)?,
        DbValue::Text(value) => dict.set_item(key, value.as_str())?,
        DbValue::Blob(value) => dict.set_item(key, PyBytes::new(py, value))?,
    }
    Ok(())
}

fn open_handle(
    py: Python<'_>,
    path: &str,
    backend: String,
    create: bool,
    read_only: bool,
) -> PyResult<Database> {
    let registry = registry()?;
    let target = resolve_path(path)?;
    let handle = py
        .detach(move || -> Result<DbHandle, DbError> {
            let options = OpenOptions {
                target,
                create,
                read_only,
            };
            let connection = if create {
                registry.create(Some(&backend), &options)?
            } else {
                registry.open(Some(&backend), &options)?
            };
            DbHandle::new(connection)
        })
        .map_err(db_error)?;
    Ok(Database { handle, read_only })
}

#[pyclass(module = "nigiri.api.db", name = "Database")]
struct Database {
    handle: DbHandle,
    read_only: bool,
}

#[pymethods]
impl Database {
    #[pyo3(signature = (sql, params=None))]
    fn select<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let params = py_params(params)?;
        let handle = self.handle.clone();
        let result = py
            .detach(move || handle.select(&sql, &params))
            .map_err(db_error)?;
        let rows = PyList::empty(py);
        for row in result.rows {
            let dict = PyDict::new(py);
            for (column, value) in result.columns.iter().zip(&row) {
                set_row_value(py, &dict, column, value)?;
            }
            rows.append(dict)?;
        }
        Ok(rows)
    }

    #[pyo3(signature = (sql, params=None))]
    fn update(
        &self,
        py: Python<'_>,
        sql: String,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        if self.read_only {
            return Err(DatabaseError::new_err(READ_ONLY_ERR));
        }
        let params = py_params(params)?;
        let handle = self.handle.clone();
        py.detach(move || handle.update(&sql, &params))
            .map_err(db_error)
    }

    #[pyo3(signature = (sql, params=None))]
    fn delete(
        &self,
        py: Python<'_>,
        sql: String,
        params: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<u64> {
        if self.read_only {
            return Err(DatabaseError::new_err(READ_ONLY_ERR));
        }
        let params = py_params(params)?;
        let handle = self.handle.clone();
        py.detach(move || handle.delete(&sql, &params))
            .map_err(db_error)
    }

    #[pyo3(signature = (sql, params=None))]
    fn execute<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        if self.read_only {
            return Err(DatabaseError::new_err(READ_ONLY_ERR));
        }
        let params = py_params(params)?;
        let handle = self.handle.clone();
        let result = py
            .detach(move || handle.execute(&sql, &params))
            .map_err(db_error)?;
        let dict = PyDict::new(py);
        dict.set_item("rows_affected", result.rows_affected)?;
        dict.set_item("last_insert_rowid", result.last_insert_rowid)?;
        Ok(dict)
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let handle = self.handle.clone();
        py.detach(move || handle.close()).map_err(db_error)
    }

    fn __enter__(slf: pyo3::PyRef<'_, Self>) -> pyo3::PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type, _exc_value, _traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_value: Option<&Bound<'_, PyAny>>,
        _traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let handle = self.handle.clone();
        match py.detach(move || handle.close()) {
            Ok(()) | Err(DbError::Closed) => Ok(()),
            Err(error) => Err(db_error(error)),
        }
    }
}

#[pyfunction]
#[pyo3(signature = (path, *, backend = "sqlite".to_owned()))]
fn create(py: Python<'_>, path: String, backend: String) -> PyResult<Database> {
    open_handle(py, &path, backend, true, false)
}

#[pyfunction]
#[pyo3(signature = (path, *, backend = "sqlite".to_owned(), read_only = false))]
fn open(py: Python<'_>, path: String, backend: String, read_only: bool) -> PyResult<Database> {
    open_handle(py, &path, backend, false, read_only)
}

pub(crate) fn add_module(py: Python<'_>, api: &Bound<'_, PyModule>) -> PyResult<()> {
    let module = PyModule::new(py, "nigiri.api.db")?;
    module.add_class::<Database>()?;
    module.add("DatabaseError", py.get_type::<DatabaseError>())?;
    module.add("DEFAULT_BACKEND", DEFAULT_BACKEND)?;
    module.add_function(wrap_pyfunction!(create, &module)?)?;
    module.add_function(wrap_pyfunction!(open, &module)?)?;
    api.add_submodule(&module)?;
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?.cast_into::<PyDict>()?;
    modules.set_item("nigiri.api.db", &module)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nigiri_agent::tools::ToolRegistry;
    use nigiri_agent::tools::test_support::stub_ctx;
    use nigiri_agent::{AgentMode, ToolOutput};
    use nigiri_db::Registry;
    use serde_json::json;

    use crate::PythonHost;

    async fn run_tool(host: &PythonHost, name: &str, input: serde_json::Value) -> ToolOutput {
        let tool = host.registry.get(name).expect("tool registered");
        let invocation = tool.tool.parse(&input).expect("input parses");
        let ctx = stub_ctx(&AgentMode::Build);
        invocation
            .execute(&ctx)
            .await
            .output
            .expect("tool succeeds")
    }

    fn host() -> PythonHost {
        PythonHost::new(Arc::new(ToolRegistry::new())).unwrap()
    }

    #[test]
    fn plugin_uses_db_crud_and_error_type() {
        host()
            .load_source(
                "db_plugin",
                r#"
import nigiri
from nigiri.api import db

conn = db.create(":memory:")
result = conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
assert result["rows_affected"] == 0
result = conn.execute("INSERT INTO items (name) VALUES (?)", ["one"])
assert result["rows_affected"] == 1 and result["last_insert_rowid"] == 1
rows = conn.select("SELECT id, name FROM items")
assert rows == [{"id": 1, "name": "one"}], rows
assert conn.update("UPDATE items SET name = ? WHERE id = ?", ["two", 1]) == 1
assert conn.select("SELECT name FROM items") == [{"name": "two"}]
assert conn.delete("DELETE FROM items WHERE id = ?", [1]) == 1
conn.close()
try:
    conn.select("SELECT 1")
    raise AssertionError("expected DatabaseError after close")
except db.DatabaseError:
    pass
"#,
            )
            .unwrap();
    }

    #[test]
    fn plugin_handles_params_nulls_blobs_and_type_errors() {
        host()
            .load_source(
                "db_params_plugin",
                r#"
import nigiri
from nigiri.api import db

conn = db.create(":memory:")
conn.execute("CREATE TABLE t (id INTEGER, flag INTEGER, s TEXT, b BLOB)")
conn.execute("INSERT INTO t VALUES (?, ?, ?, ?)", [1, True, None, bytearray(b"\x00\x01")])
rows = conn.select("SELECT id, flag, s, b FROM t")
assert rows[0]["id"] == 1
assert rows[0]["flag"] == 1
assert rows[0]["s"] is None
assert rows[0]["b"] == b"\x00\x01"
try:
    conn.execute("INSERT INTO t VALUES (?, ?, ?, ?)", [object(), 0, "", b""])
    raise AssertionError("expected TypeError")
except TypeError:
    pass
"#,
            )
            .unwrap();
    }

    #[test]
    fn plugin_file_database_readonly_and_missing_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("data.db");
        let path = path.to_str().unwrap();
        let source = format!(
            r#"
import nigiri
from nigiri.api import db

path = {path:?}
conn = db.create(path)
conn.execute("CREATE TABLE t (v TEXT)")
conn.execute("INSERT INTO t VALUES (?)", ["kept"])
conn.close()

with db.open(path) as opened:
    assert opened.select("SELECT v FROM t") == [{{"v": "kept"}}]

ro = db.open(path, read_only=True)
assert ro.select("SELECT v FROM t") == [{{"v": "kept"}}]
for call in (
    lambda: ro.execute("INSERT INTO t VALUES (2)"),
    lambda: ro.update("UPDATE t SET v = 2"),
    lambda: ro.delete("DELETE FROM t"),
):
    try:
        call()
        raise AssertionError("expected DatabaseError on read-only handle")
    except db.DatabaseError:
        pass

try:
    db.create(path)
    raise AssertionError("expected DatabaseError for existing file")
except db.DatabaseError:
    pass
try:
    db.open(path + ".missing")
    raise AssertionError("expected DatabaseError for missing file")
except db.DatabaseError:
    pass
"#,
            path = path
        );
        host().load_source("db_file_plugin", &source).unwrap();
    }

    #[test]
    fn plugin_context_exit_allows_closed_handle() {
        host()
            .load_source(
                "db_context_plugin",
                r#"
import nigiri
from nigiri.api import db

with db.create(":memory:") as conn:
    conn.close()

try:
    with db.create(":memory:") as conn:
        conn.close()
        raise ValueError("body")
except ValueError as error:
    assert str(error) == "body"
else:
    raise AssertionError("expected ValueError")
"#,
            )
            .unwrap();
    }

    #[test]
    fn distinct_database_registries_are_rejected() {
        let _host = host();
        let Err(error) =
            PythonHost::with_db(Arc::new(ToolRegistry::new()), Arc::new(Registry::default()))
        else {
            panic!("expected a registry conflict");
        };
        assert!(
            error
                .to_string()
                .contains("already uses a different registry"),
            "got {error}"
        );
    }

    #[test]
    fn plugin_unknown_backend_raises_database_error() {
        host()
            .load_source(
                "db_backend_plugin",
                r#"
import nigiri
from nigiri.api import db

try:
    db.create(":memory:", backend="nope")
    raise AssertionError("expected DatabaseError")
except db.DatabaseError as error:
    assert "nope" in str(error) and "sqlite" in str(error), str(error)
"#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn python_handler_tool_uses_db() {
        let host = host();
        host.load_source(
            "db_tool_plugin",
            r#"
import nigiri
from nigiri.api import db

def lookup(input, ctx):
    conn = db.create(":memory:")
    conn.execute("CREATE TABLE items (name TEXT)")
    conn.execute("INSERT INTO items VALUES (?)", [input["name"]])
    rows = conn.select("SELECT name FROM items")
    return rows[0]["name"]

nigiri.api.register_tool({
    "name": "db_lookup",
    "description": "Look up a name in a database",
    "schema": {
        "type": "object",
        "properties": {"name": {"type": "string", "required": True}},
    },
    "handler": lookup,
})
"#,
        )
        .unwrap();
        let output = run_tool(&host, "db_lookup", json!({"name": "Rui"})).await;
        let ToolOutput::Plain(text) = output else {
            panic!("expected plain output");
        };
        assert_eq!(text.text, "Rui");
    }
}
