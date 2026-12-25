use std::borrow::Cow;
use std::sync::Arc;

use nigiri_agent::tools::registry::{
    ExecFuture, HeaderFuture, HeaderResult, ParseError, ToolExecResult, ToolInvocation,
};
use nigiri_agent::tools::schema::{ParamSchema, to_json_schema, validate};
use nigiri_agent::tools::{DescriptionContext, Tool, ToolAudience, ToolContext};
use nigiri_agent::{TextOutput, ToolOutput};
use pyo3::types::PyAnyMethods;
use pyo3::{Bound, Py, PyAny, Python, pyclass};
use serde_json::Value;

use crate::{PluginRunOutput, json_to_py, py_to_json};

const TOOL_HANDLER_RETURN_ERR: &str =
    "tool handler must return a string or {'llm_output': string, 'is_error'?: bool}";
const FORMAT_MARKDOWN: &str = "markdown";

pub(crate) struct PendingTool {
    pub(crate) name: Arc<str>,
    pub(crate) description: String,
    pub(crate) schema: &'static ParamSchema,
    pub(crate) audience: ToolAudience,
    pub(crate) kind: Option<Arc<str>>,
    pub(crate) handler: Py<PyAny>,
}

#[pyclass(name = "Context")]
pub struct PyContext {
    #[pyo3(get)]
    pub tool_use_id: Option<String>,
}

pub(crate) struct PyTool {
    name: Arc<str>,
    description: String,
    schema: &'static ParamSchema,
    audience: ToolAudience,
    kind: Option<Arc<str>>,
    handler: Arc<Py<PyAny>>,
    plugin: Arc<str>,
}

impl PyTool {
    pub(crate) fn new(tool: PendingTool, plugin: Arc<str>) -> Self {
        Self {
            name: tool.name,
            description: tool.description,
            schema: tool.schema,
            audience: tool.audience,
            kind: tool.kind,
            handler: Arc::new(tool.handler),
            plugin,
        }
    }
}

impl Tool for PyTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        Cow::Borrowed(&self.description)
    }

    fn schema(&self) -> Value {
        to_json_schema(self.schema)
    }

    fn audience(&self) -> ToolAudience {
        self.audience
    }

    fn tool_kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let input = validate(self.schema, input.clone())?;
        Ok(Box::new(PyToolInvocation {
            tool: Arc::clone(&self.name),
            plugin: Arc::clone(&self.plugin),
            handler: Arc::clone(&self.handler),
            input,
        }))
    }
}

struct PyToolInvocation {
    tool: Arc<str>,
    plugin: Arc<str>,
    handler: Arc<Py<PyAny>>,
    input: Value,
}

impl ToolInvocation for PyToolInvocation {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(self.tool.to_string()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let handler = Arc::clone(&self.handler);
        let input = self.input;
        let tool = self.tool;
        let plugin = self.plugin;
        let tool_use_id = ctx.tool_use_id.clone();
        Box::pin(async move {
            let joined = tokio::task::spawn_blocking(move || {
                Python::attach(|py| call_handler(py, handler.bind(py), input, tool_use_id))
            })
            .await;
            match joined {
                Ok(Ok(reply)) => reply.into_exec_result(),
                Ok(Err(message)) => {
                    ToolExecResult::from(Err(format!("plugin {plugin} tool {tool}: {message}")))
                }
                Err(error) => ToolExecResult::from(Err(format!(
                    "plugin {plugin} tool {tool} crashed: {error}"
                ))),
            }
        })
    }
}

pub(crate) fn call_handler(
    py: Python<'_>,
    handler: &Bound<'_, PyAny>,
    input: Value,
    tool_use_id: Option<String>,
) -> Result<HandlerReply, String> {
    let py_input = json_to_py(py, &input).map_err(|e| format!("convert input: {e}"))?;
    let py_ctx =
        Py::new(py, PyContext { tool_use_id }).map_err(|e| format!("create context: {e}"))?;
    let result = handler
        .call1((py_input, py_ctx))
        .map_err(|e| e.to_string())?;
    let value = py_to_json(py, &result).map_err(|e| format!("result is not JSON: {e}"))?;
    parse_reply(value)
}

pub(crate) enum OutputFormat {
    Plain,
    Markdown,
}

pub(crate) struct HandlerReply {
    result: Result<String, String>,
    format: OutputFormat,
    annotation: Option<String>,
    written_path: Option<String>,
    state: Option<Value>,
}

impl HandlerReply {
    pub(crate) fn into_run_output(self) -> PluginRunOutput {
        match self.result {
            Ok(text) => PluginRunOutput {
                text,
                is_error: false,
            },
            Err(text) => PluginRunOutput {
                text,
                is_error: true,
            },
        }
    }

    fn into_exec_result(self) -> ToolExecResult {
        let output = self.result.map(|text| {
            let inner = TextOutput {
                state: self.state,
                ..TextOutput::from(text)
            };
            match self.format {
                OutputFormat::Markdown => ToolOutput::Markdown(inner),
                OutputFormat::Plain => ToolOutput::Plain(inner),
            }
        });
        ToolExecResult {
            output,
            annotation: self.annotation,
            written_path: self.written_path,
            moved: None,
        }
    }
}

fn parse_reply(value: Value) -> Result<HandlerReply, String> {
    match value {
        Value::String(text) => Ok(HandlerReply {
            result: Ok(text),
            format: OutputFormat::Plain,
            annotation: None,
            written_path: None,
            state: None,
        }),
        Value::Object(mut map) => {
            let Some(Value::String(text)) = map.remove("llm_output") else {
                return Err(TOOL_HANDLER_RETURN_ERR.to_owned());
            };
            let is_error = map
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let annotation = map
                .get("annotation")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let written_path = map
                .get("written_path")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let format = match map.get("format").and_then(Value::as_str) {
                Some(FORMAT_MARKDOWN) => OutputFormat::Markdown,
                _ => OutputFormat::Plain,
            };
            let state = map.remove("state");
            Ok(HandlerReply {
                result: if is_error { Err(text) } else { Ok(text) },
                format,
                annotation,
                written_path,
                state,
            })
        }
        _ => Err(TOOL_HANDLER_RETURN_ERR.to_owned()),
    }
}
