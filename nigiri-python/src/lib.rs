mod tool;

use std::cell::RefCell;
use std::ffi::CString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nigiri_agent::tools::registry::{RegistryError, ToolSource};
use nigiri_agent::tools::schema::try_from_json;
use nigiri_agent::tools::{Tool, ToolAudience, ToolRegistry};
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::types::{PyAnyMethods, PyDict, PyDictMethods, PyModule, PyModuleMethods};
use pyo3::{Bound, PyAny, PyResult, Python, pyfunction, wrap_pyfunction};
use serde_json::Value;

use crate::tool::{PendingTool, PyContext, PyTool};

const BRIDGE_MODULE: &str = "nigiri";
const API_MODULE: &str = "nigiri.api";
const TOOL_NAME_MAX: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum PythonError {
    #[error("python error in plugin {plugin}: {message}")]
    Python { plugin: String, message: String },
    #[error("io error loading plugin {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("plugin {plugin} attempted to shadow existing tool '{tool}'")]
    NameConflict { plugin: String, tool: String },
}

thread_local! {
    /// Tools a plugin registers while its source runs. The loader on this
    /// thread drains them into the registry once `exec` returns.
    static PENDING_TOOLS: RefCell<Option<Vec<PendingTool>>> = const { RefCell::new(None) };
}

pub struct PythonHost {
    registry: Arc<ToolRegistry>,
}

impl PythonHost {
    pub fn new(registry: Arc<ToolRegistry>) -> Result<Self, PythonError> {
        Python::attach(ensure_module).map_err(|error| PythonError::Python {
            plugin: "<init>".to_owned(),
            message: error.to_string(),
        })?;
        Ok(Self { registry })
    }

    pub fn load_source(&self, plugin: &str, source: &str) -> Result<(), PythonError> {
        self.load(plugin, source, Path::new(&format!("{plugin}.py")), None)
    }

    pub fn load_file(&self, plugin: &str, path: &Path) -> Result<(), PythonError> {
        let source = fs::read_to_string(path).map_err(|source| PythonError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.load(plugin, &source, path, path.parent())
    }

    fn load(
        &self,
        plugin: &str,
        source: &str,
        path: &Path,
        dir: Option<&Path>,
    ) -> Result<(), PythonError> {
        PENDING_TOOLS.with(|pending| *pending.borrow_mut() = Some(Vec::new()));
        let executed = Python::attach(|py| -> PyResult<()> {
            ensure_module(py)?;
            if let Some(dir) = dir {
                add_sys_path(py, dir)?;
            }
            exec_source(py, plugin, source, path)
        });
        let pending = PENDING_TOOLS.with(|pending| pending.borrow_mut().take().unwrap_or_default());
        executed.map_err(|error| PythonError::Python {
            plugin: plugin.to_owned(),
            message: error.to_string(),
        })?;

        let plugin: Arc<str> = Arc::from(plugin);
        let source = ToolSource {
            plugin: Arc::clone(&plugin),
        };
        let entries = pending
            .into_iter()
            .map(|tool| {
                let tool = Arc::new(PyTool::new(tool, Arc::clone(&plugin))) as Arc<dyn Tool>;
                (tool, source.clone())
            })
            .collect();
        self.registry
            .replace_plugin(&plugin, entries)
            .map_err(|error| match error {
                RegistryError::NameConflict { name, .. } => PythonError::NameConflict {
                    plugin: plugin.to_string(),
                    tool: name,
                },
            })
    }
}

fn ensure_module(py: Python<'_>) -> PyResult<()> {
    let sys = py.import("sys")?;
    let modules = sys.getattr("modules")?.cast_into::<PyDict>()?;
    if modules.contains(BRIDGE_MODULE)? {
        return Ok(());
    }
    let bridge = PyModule::new(py, BRIDGE_MODULE)?;
    let api = PyModule::new(py, API_MODULE)?;
    api.add_function(wrap_pyfunction!(register_tool, &api)?)?;
    api.add_class::<PyContext>()?;
    bridge.add_submodule(&api)?;
    modules.set_item(BRIDGE_MODULE, &bridge)?;
    modules.set_item(API_MODULE, &api)?;
    Ok(())
}

fn add_sys_path(py: Python<'_>, dir: &Path) -> PyResult<()> {
    let sys = py.import("sys")?;
    let path = sys.getattr("path")?;
    let dir = dir.to_string_lossy();
    let present: bool = path
        .call_method1("__contains__", (dir.as_ref(),))?
        .extract()?;
    if !present {
        path.call_method1("insert", (0, dir.as_ref()))?;
    }
    Ok(())
}

fn exec_source(py: Python<'_>, plugin: &str, source: &str, path: &Path) -> PyResult<()> {
    let code = CString::new(source)
        .map_err(|_| PyValueError::new_err("plugin source contains a NUL byte"))?;
    let file_name = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| PyValueError::new_err("plugin path contains a NUL byte"))?;
    let module_name = CString::new(format!("nigiri_plugin_{}", sanitize_identifier(plugin)))
        .map_err(|_| PyValueError::new_err("plugin name contains a NUL byte"))?;
    PyModule::from_code(
        py,
        code.as_c_str(),
        file_name.as_c_str(),
        module_name.as_c_str(),
    )?;
    Ok(())
}

fn sanitize_identifier(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[pyfunction]
fn register_tool(spec: &Bound<'_, PyDict>) -> PyResult<()> {
    let name = required_string(spec, "name")?;
    if !is_valid_tool_name(&name) {
        return Err(PyValueError::new_err(format!(
            "register_tool: invalid name '{name}'"
        )));
    }
    let description = required_string(spec, "description")?;
    if description.trim().is_empty() {
        return Err(PyValueError::new_err(
            "register_tool: description must be non-empty",
        ));
    }
    let handler = spec
        .get_item("handler")?
        .ok_or_else(|| PyValueError::new_err("register_tool: missing 'handler'"))?;
    if !handler.is_callable() {
        return Err(PyValueError::new_err(
            "register_tool: 'handler' must be callable",
        ));
    }
    let schema_value = spec
        .get_item("schema")?
        .ok_or_else(|| PyValueError::new_err("register_tool: missing 'schema'"))?;
    let schema_json = py_to_json(spec.py(), &schema_value)?;
    let schema = try_from_json(&schema_json).map_err(|error| {
        PyValueError::new_err(format!("register_tool: invalid schema: {error}"))
    })?;
    let audience = parse_audiences(spec)?;
    let kind = optional_string(spec, "kind")?.map(Arc::from);
    let tool = PendingTool {
        name: Arc::from(name.as_str()),
        description,
        schema,
        audience,
        kind,
        handler: handler.unbind(),
    };
    PENDING_TOOLS.with(|pending| {
        let mut pending = pending.borrow_mut();
        let Some(list) = pending.as_mut() else {
            return Err(PyRuntimeError::new_err(
                "register_tool called outside a plugin load",
            ));
        };
        list.push(tool);
        Ok(())
    })
}

fn required_string(spec: &Bound<'_, PyDict>, key: &str) -> PyResult<String> {
    let value = spec
        .get_item(key)?
        .ok_or_else(|| PyValueError::new_err(format!("register_tool: missing '{key}'")))?;
    value
        .extract::<String>()
        .map_err(|_| PyValueError::new_err(format!("register_tool: '{key}' must be a string")))
}

fn optional_string(spec: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<String>> {
    let Some(value) = spec.get_item(key)? else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    value
        .extract::<String>()
        .map(Some)
        .map_err(|_| PyValueError::new_err(format!("register_tool: '{key}' must be a string")))
}

fn parse_audiences(spec: &Bound<'_, PyDict>) -> PyResult<ToolAudience> {
    let Some(value) = spec.get_item("audiences")? else {
        return Ok(ToolAudience::default());
    };
    if value.is_none() {
        return Ok(ToolAudience::default());
    }
    let names: Vec<String> = value.extract().map_err(|_| {
        PyValueError::new_err("register_tool: 'audiences' must be a list of strings")
    })?;
    if names.is_empty() {
        return Err(PyValueError::new_err(
            "register_tool: 'audiences' must be omitted or non-empty",
        ));
    }
    let mut audience = ToolAudience::empty();
    for name in names {
        match name.as_str() {
            "all" => audience |= ToolAudience::all(),
            other => {
                let flag = ToolAudience::parse_name(other)
                    .ok_or_else(|| PyValueError::new_err(format!("unknown audience: {other}")))?;
                audience |= flag;
            }
        }
    }
    Ok(audience)
}

fn is_valid_tool_name(name: &str) -> bool {
    if name.is_empty() || name.len() > TOOL_NAME_MAX {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().expect("name is non-empty");
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn py_to_json(py: Python<'_>, value: &Bound<'_, PyAny>) -> PyResult<Value> {
    let text: String = py
        .import("json")?
        .call_method1("dumps", (value,))?
        .extract()?;
    serde_json::from_str(&text)
        .map_err(|error| PyValueError::new_err(format!("value is not JSON: {error}")))
}

pub(crate) fn json_to_py<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    py.import("json")?
        .call_method1("loads", (value.to_string(),))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nigiri_agent::AgentMode;
    use nigiri_agent::ToolOutput;
    use nigiri_agent::tools::test_support::stub_ctx;
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const HELLO_PLUGIN: &str = r#"
import nigiri

def greet(input, ctx):
    return {"llm_output": f"hello {input['name']}"}

nigiri.api.register_tool({
    "name": "greet",
    "description": "Greet someone",
    "schema": {
        "type": "object",
        "properties": {"name": {"type": "string", "required": True}},
    },
    "handler": greet,
})
"#;

    async fn run_tool(host: &PythonHost, name: &str, input: Value) -> ToolOutput {
        let tool = host.registry.get(name).expect("tool registered");
        let invocation = tool.tool.parse(&input).expect("input parses");
        let ctx = stub_ctx(&AgentMode::Build);
        invocation
            .execute(&ctx)
            .await
            .output
            .expect("tool succeeds")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plugin_registers_and_runs_tool() {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_source("hello_plugin", HELLO_PLUGIN).unwrap();
        let output = run_tool(&host, "greet", json!({"name": "Rui"})).await;
        let ToolOutput::Plain(text) = output else {
            panic!("expected plain output");
        };
        assert_eq!(text.text, "hello Rui");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn error_result_is_tool_error() {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_source(
            "error_plugin",
            r#"
import nigiri

nigiri.api.register_tool({
    "name": "fail",
    "description": "Always fails",
    "schema": {"type": "object", "properties": {}},
    "handler": lambda input, ctx: {"llm_output": "nope", "is_error": True},
})
"#,
        )
        .unwrap();
        let tool = host.registry.get("fail").unwrap();
        let invocation = tool.tool.parse(&json!({})).unwrap();
        let ctx = stub_ctx(&AgentMode::Build);
        let result = invocation.execute(&ctx).await;
        assert_eq!(result.output.unwrap_err(), "nope");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plugin_can_import_sibling_module() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("helper.py"),
            "def greeting(name):\n    return f\"hi {name}\"\n",
        )
        .unwrap();
        let plugin = dir.path().join("plugin.py");
        std::fs::write(
            &plugin,
            r#"
import nigiri
from helper import greeting

nigiri.api.register_tool({
    "name": "greet_module",
    "description": "Greet via sibling module",
    "schema": {
        "type": "object",
        "properties": {"name": {"type": "string", "required": True}},
    },
    "handler": lambda input, ctx: greeting(input["name"]),
})
"#,
        )
        .unwrap();

        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_file("module_plugin", &plugin).unwrap();
        let output = run_tool(&host, "greet_module", json!({"name": "Ana"})).await;
        let ToolOutput::Plain(text) = output else {
            panic!("expected plain output");
        };
        assert_eq!(text.text, "hi Ana");
    }

    #[test_case("register_tool({})", "missing 'name'"; "missing_name")]
    #[test_case(r#"register_tool({"name": "1bad", "description": "x", "schema": {"type": "object", "properties": {}}, "handler": len})"#, "invalid name"; "invalid_name")]
    #[test_case(r#"register_tool({"name": "ok", "description": "", "schema": {"type": "object", "properties": {}}, "handler": len})"#, "description must be non-empty"; "empty_description")]
    #[test_case(r#"register_tool({"name": "ok", "description": "x", "schema": {"type": "object", "properties": {}}, "handler": 1})"#, "must be callable"; "non_callable_handler")]
    fn invalid_registration_fails_with_message(source: &str, expected: &str) {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        let error = host
            .load_source(
                "bad_plugin",
                &format!("import nigiri\nnigiri.api.{source}\n"),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "got: {error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_uses_agent_context() {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_source(
            "ctx_plugin",
            r#"
import nigiri

nigiri.api.register_tool({
    "name": "ctx_tool",
    "description": "Reads the tool use id",
    "schema": {"type": "object", "properties": {}},
    "handler": lambda input, ctx: ctx.tool_use_id or "none",
})
"#,
        )
        .unwrap();
        let tool = host.registry.get("ctx_tool").unwrap();
        let invocation = tool.tool.parse(&json!({})).unwrap();
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.tool_use_id = Some("call-123".to_owned());
        let result = invocation.execute(&ctx).await;
        let ToolOutput::Plain(text) = result.output.unwrap() else {
            panic!("expected plain output");
        };
        assert_eq!(text.text, "call-123");
    }

    #[test]
    fn load_failure_rolls_back_pending_tools() {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        let error = host
            .load_source(
                "broken_plugin",
                r#"
import nigiri
nigiri.api.register_tool({
    "name": "partial",
    "description": "Registered before the crash",
    "schema": {"type": "object", "properties": {}},
    "handler": lambda input, ctx: "ok",
})
raise RuntimeError("boom")
"#,
            )
            .unwrap_err();
        assert!(error.to_string().contains("boom"));
        assert!(host.registry.get("partial").is_none());
    }

    #[test]
    fn duplicate_tool_name_is_reported() {
        let host = PythonHost::new(Arc::new(ToolRegistry::new())).unwrap();
        host.load_source("hello_plugin", HELLO_PLUGIN).unwrap();
        let error = host.load_source("other_plugin", HELLO_PLUGIN).unwrap_err();
        assert!(matches!(error, PythonError::NameConflict { tool, .. } if tool == "greet"));
    }
}
