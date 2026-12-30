use std::collections::HashSet;
use std::io;

use nigiri_agent::tools::schema::{self, ParamSchema};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::error::ScriptError;

pub(crate) const PROTOCOL_VERSION: u64 = 1;
pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
pub const MAX_TOOL_NAME_LEN: usize = 64;
pub const MAX_SCRIPT_NAME_LEN: usize = 64;
pub const NIGIRI_ENV_PREFIX: &str = "NIGIRI_";

pub(crate) const METHOD_TOOLS_LIST: &str = "tools/list";
pub(crate) const METHOD_TOOLS_CALL: &str = "tools/call";
pub(crate) const METHOD_RUN: &str = "run";

const TOOL_NAME_RULE: &str =
    "tool names must match [A-Za-z_][A-Za-z0-9_]* and be at most 64 characters";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRunOutput {
    pub text: String,
    pub is_error: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CallContext {
    pub session_id: Option<String>,
    pub tool_use_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct EmptyParams {}

#[derive(Debug, Serialize)]
pub(crate) struct ToolCallParams<'a> {
    pub name: &'a str,
    pub input: &'a Value,
    pub context: &'a CallContext,
}

#[derive(Debug, Serialize)]
pub(crate) struct RunParams<'a> {
    pub input: &'a Value,
    pub context: &'a CallContext,
}

#[derive(Debug, Serialize)]
struct Request<'a, P: Serialize> {
    id: u64,
    method: &'a str,
    params: P,
}

#[derive(Debug)]
pub(crate) struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub parsed: &'static ParamSchema,
    pub kind: Option<String>,
}

#[derive(Debug)]
pub(crate) enum ResponseBody {
    Result(Value),
    Error(String),
}

#[derive(Debug)]
pub(crate) struct Response {
    pub id: u64,
    pub body: ResponseBody,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineOverflow {
    Reject,
    Discard,
}

#[derive(Default)]
pub(crate) struct LineReader {
    buf: Vec<u8>,
    oversized: bool,
}

impl LineReader {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn read<R: AsyncBufRead + Unpin>(
        &mut self,
        reader: &mut R,
        max: usize,
        overflow: LineOverflow,
    ) -> io::Result<LineRead> {
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                if self.oversized {
                    self.reset();
                    return Ok(LineRead::TooLong);
                }
                if self.buf.is_empty() {
                    return Ok(LineRead::Eof);
                }
                return Ok(self.take_line());
            }
            let newline = chunk.iter().position(|&byte| byte == b'\n');
            let take = newline.unwrap_or(chunk.len());
            if !self.oversized {
                if self.buf.len() + take > max {
                    match overflow {
                        LineOverflow::Reject => {
                            self.reset();
                            return Ok(LineRead::TooLong);
                        }
                        LineOverflow::Discard => {
                            self.buf.clear();
                            self.oversized = true;
                        }
                    }
                } else {
                    self.buf.extend_from_slice(&chunk[..take]);
                }
            }
            reader.consume(take + usize::from(newline.is_some()));
            if newline.is_some() {
                if self.oversized {
                    self.reset();
                    return Ok(LineRead::TooLong);
                }
                return Ok(self.take_line());
            }
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.oversized = false;
    }

    fn take_line(&mut self) -> LineRead {
        let mut end = self.buf.len();
        if end > 0 && self.buf[end - 1] == b'\r' {
            end -= 1;
        }
        let result = match std::str::from_utf8(&self.buf[..end]) {
            Ok(line) => LineRead::Line(line.to_owned()),
            Err(_) => LineRead::InvalidUtf8,
        };
        self.reset();
        result
    }
}

pub(crate) fn encode_request<P: Serialize>(
    id: u64,
    method: &str,
    params: &P,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(&Request { id, method, params })?;
    line.push(b'\n');
    Ok(line)
}

pub(crate) fn parse_response(line: &str) -> Result<Response, String> {
    let value: Value = serde_json::from_str(line).map_err(|err| format!("invalid JSON: {err}"))?;
    let Some(object) = value.as_object() else {
        return Err("response must be a JSON object".to_owned());
    };
    let id = object
        .get("id")
        .ok_or_else(|| "response is missing 'id'".to_owned())?
        .as_u64()
        .ok_or_else(|| "response 'id' must be a non-negative integer".to_owned())?;
    match (object.get("result"), object.get("error")) {
        (Some(_), Some(_)) => Err("response has both 'result' and 'error'".to_owned()),
        (None, None) => Err("response has neither 'result' nor 'error'".to_owned()),
        (Some(result), None) => Ok(Response {
            id,
            body: ResponseBody::Result(result.clone()),
        }),
        (None, Some(error)) => {
            let message = error
                .as_str()
                .ok_or_else(|| "response 'error' must be a string".to_owned())?;
            Ok(Response {
                id,
                body: ResponseBody::Error(message.to_owned()),
            })
        }
    }
}

pub(crate) fn parse_handshake(
    script: &str,
    result: &Value,
) -> Result<Vec<ToolDefinition>, ScriptError> {
    let Some(object) = result.as_object() else {
        return Err(handshake_error(
            script,
            "tools/list result must be an object",
        ));
    };
    match object.get("protocol").and_then(Value::as_u64) {
        Some(PROTOCOL_VERSION) => {}
        Some(version) => {
            return Err(handshake_error(
                script,
                format!("unsupported protocol version {version} (expected {PROTOCOL_VERSION})"),
            ));
        }
        None => {
            return Err(handshake_error(
                script,
                format!("missing or invalid protocol version (expected {PROTOCOL_VERSION})"),
            ));
        }
    }
    let Some(tools) = object.get("tools").and_then(Value::as_array) else {
        return Err(handshake_error(
            script,
            "tools/list result is missing the 'tools' array",
        ));
    };
    let mut definitions = Vec::with_capacity(tools.len());
    let mut seen = HashSet::with_capacity(tools.len());
    for (index, entry) in tools.iter().enumerate() {
        let fallback = format!("tools[{index}]");
        let Some(tool) = entry.as_object() else {
            return Err(invalid_tool(
                script,
                &fallback,
                "tool definition must be an object",
            ));
        };
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            return Err(invalid_tool(
                script,
                &fallback,
                "tool definition needs a string 'name'",
            ));
        };
        if !is_valid_tool_name(name) {
            return Err(ScriptError::InvalidName {
                script: script.to_owned(),
                name: name.to_owned(),
                reason: TOOL_NAME_RULE.to_owned(),
            });
        }
        if !seen.insert(name.to_owned()) {
            return Err(ScriptError::DuplicateTool {
                script: script.to_owned(),
                name: name.to_owned(),
            });
        }
        let description = match tool.get("description") {
            Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
            Some(Value::String(_)) => {
                return Err(invalid_tool(
                    script,
                    name,
                    "'description' must not be empty",
                ));
            }
            Some(_) => {
                return Err(invalid_tool(script, name, "'description' must be a string"));
            }
            None => {
                return Err(invalid_tool(
                    script,
                    name,
                    "tool definition is missing 'description'",
                ));
            }
        };
        let Some(schema_value) = tool.get("schema") else {
            return Err(invalid_tool(
                script,
                name,
                "tool definition is missing 'schema'",
            ));
        };
        let parsed = schema::try_from_json(schema_value)
            .map_err(|reason| invalid_tool(script, name, format!("invalid schema: {reason}")))?;
        let kind = match tool.get("kind") {
            None => None,
            Some(Value::String(kind)) => Some(kind.clone()),
            Some(_) => return Err(invalid_tool(script, name, "'kind' must be a string")),
        };
        definitions.push(ToolDefinition {
            name: name.to_owned(),
            description,
            schema: schema_value.clone(),
            parsed,
            kind,
        });
    }
    Ok(definitions)
}

pub(crate) fn parse_tool_result(
    script: &str,
    tool: &str,
    value: &Value,
) -> Result<ScriptRunOutput, ScriptError> {
    parse_run_output(value).map_err(|message| ScriptError::InvalidResult {
        script: script.to_owned(),
        tool: tool.to_owned(),
        message,
    })
}

pub(crate) fn parse_run_result(
    script: &str,
    value: &Value,
) -> Result<ScriptRunOutput, ScriptError> {
    parse_run_output(value).map_err(|message| ScriptError::InvalidRunResult {
        script: script.to_owned(),
        message,
    })
}

fn parse_run_output(value: &Value) -> Result<ScriptRunOutput, String> {
    match value {
        Value::String(text) => Ok(ScriptRunOutput {
            text: text.clone(),
            is_error: false,
        }),
        Value::Object(object) => {
            let text = object
                .get("output")
                .ok_or_else(|| "result object is missing 'output'".to_owned())?
                .as_str()
                .ok_or_else(|| "'output' must be a string".to_owned())?
                .to_owned();
            let is_error = match object.get("is_error") {
                None => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return Err("'is_error' must be a boolean".to_owned()),
            };
            Ok(ScriptRunOutput { text, is_error })
        }
        other => Err(format!(
            "result must be a string or an object with a string 'output', got {}",
            json_kind(other)
        )),
    }
}

pub fn is_valid_tool_name(name: &str) -> bool {
    name.len() <= MAX_TOOL_NAME_LEN && is_identifier(name)
}

pub fn is_valid_script_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SCRIPT_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

pub fn is_valid_env_name(name: &str) -> bool {
    is_identifier(name)
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn handshake_error(script: &str, message: impl Into<String>) -> ScriptError {
    ScriptError::Handshake {
        script: script.to_owned(),
        message: message.into(),
    }
}

fn invalid_tool(script: &str, tool: &str, message: impl Into<String>) -> ScriptError {
    ScriptError::InvalidTool {
        script: script.to_owned(),
        tool: tool.to_owned(),
        message: message.into(),
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use test_case::test_case;
    use tokio::io::AsyncWriteExt;

    use super::*;

    const SCRIPT: &str = "demo";

    fn tool(name: &str) -> Value {
        json!({
            "name": name,
            "description": "Search notes",
            "schema": {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]},
            "kind": "execute"
        })
    }

    fn handshake(tools: Vec<Value>) -> Value {
        json!({"protocol": PROTOCOL_VERSION, "tools": tools})
    }

    #[test]
    fn parses_string_result_response() {
        let response = parse_response(r#"{"id":7,"result":"plain text"}"#).unwrap();
        assert_eq!(response.id, 7);
        let ResponseBody::Result(value) = response.body else {
            panic!("expected result");
        };
        assert_eq!(value, json!("plain text"));
    }

    #[test]
    fn parses_object_result_and_error_responses() {
        let object =
            parse_response(r#"{"id":2,"result":{"output":"done","is_error":true}}"#).unwrap();
        assert_eq!(object.id, 2);
        let ResponseBody::Result(value) = object.body else {
            panic!("expected result");
        };
        assert_eq!(value, json!({"output": "done", "is_error": true}));

        let error = parse_response(r#"{"id":3,"error":"boom"}"#).unwrap();
        assert_eq!(error.id, 3);
        let ResponseBody::Error(message) = error.body else {
            panic!("expected error");
        };
        assert_eq!(message, "boom");
    }

    #[test_case("not json" ; "invalid json")]
    #[test_case("[]" ; "not an object")]
    #[test_case(r#"{"result":"x"}"# ; "missing id")]
    #[test_case(r#"{"id":"1","result":"x"}"# ; "string id")]
    #[test_case(r#"{"id":-1,"result":"x"}"# ; "negative id")]
    #[test_case(r#"{"id":1}"# ; "missing body")]
    #[test_case(r#"{"id":1,"result":"x","error":"y"}"# ; "both body keys")]
    #[test_case(r#"{"id":1,"error":42}"# ; "non-string error")]
    fn rejects_malformed_responses(line: &str) {
        assert!(parse_response(line).is_err(), "{line}");
    }

    #[test]
    fn serializes_requests_with_v1_framing() {
        let context = CallContext {
            session_id: Some("s1".to_owned()),
            tool_use_id: Some("t1".to_owned()),
        };
        let line = encode_request(
            2,
            METHOD_TOOLS_CALL,
            &ToolCallParams {
                name: "search",
                input: &json!({"q": "x"}),
                context: &context,
            },
        )
        .unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        let value: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(
            value,
            json!({"id": 2, "method": "tools/call", "params": {"name": "search", "input": {"q": "x"}, "context": {"session_id": "s1", "tool_use_id": "t1"}}})
        );

        let empty_context = CallContext::default();
        let run = encode_request(
            3,
            METHOD_RUN,
            &RunParams {
                input: &json!({}),
                context: &empty_context,
            },
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&run).unwrap();
        assert_eq!(
            value,
            json!({"id": 3, "method": "run", "params": {"input": {}, "context": {"session_id": null, "tool_use_id": null}}})
        );

        let list = encode_request(1, METHOD_TOOLS_LIST, &EmptyParams {}).unwrap();
        let value: Value = serde_json::from_slice(&list).unwrap();
        assert_eq!(
            value,
            json!({"id": 1, "method": "tools/list", "params": {}})
        );
    }

    #[test]
    fn accepts_valid_handshake() {
        let definitions = parse_handshake(SCRIPT, &handshake(vec![tool("search")])).unwrap();
        assert_eq!(definitions.len(), 1);
        let definition = &definitions[0];
        assert_eq!(definition.name, "search");
        assert_eq!(definition.description, "Search notes");
        assert_eq!(definition.kind.as_deref(), Some("execute"));
        assert_eq!(definition.schema["required"], json!(["q"]));
    }

    #[test]
    fn accepts_empty_tools_and_optional_kind() {
        assert!(
            parse_handshake(SCRIPT, &handshake(vec![]))
                .unwrap()
                .is_empty()
        );
        let mut entry = tool("plain");
        entry.as_object_mut().unwrap().remove("kind");
        let definitions = parse_handshake(SCRIPT, &handshake(vec![entry])).unwrap();
        assert!(definitions[0].kind.is_none());
    }

    #[test]
    fn rejects_invalid_handshake_results() {
        let cases: Vec<(&str, Value)> = vec![
            ("not object", json!("nope")),
            ("wrong protocol", json!({"protocol": 2, "tools": []})),
            ("missing protocol", json!({"tools": []})),
            ("missing tools", json!({"protocol": 1})),
            ("tools not array", json!({"protocol": 1, "tools": {}})),
            ("tool not object", handshake(vec![json!("search")])),
            (
                "missing name",
                handshake(vec![json!({"description": "d", "schema": {}})]),
            ),
            (
                "non-string name",
                handshake(vec![json!({"name": 1, "description": "d", "schema": {}})]),
            ),
            (
                "missing description",
                handshake(vec![json!({"name": "ok", "schema": {}})]),
            ),
            (
                "empty description",
                handshake(vec![
                    json!({"name": "ok", "description": "  ", "schema": {}}),
                ]),
            ),
            (
                "missing schema",
                handshake(vec![json!({"name": "ok", "description": "d"})]),
            ),
            (
                "invalid schema",
                handshake(vec![
                    json!({"name": "ok", "description": "d", "schema": {"type": "array"}}),
                ]),
            ),
            (
                "non-string kind",
                handshake(vec![
                    json!({"name": "ok", "description": "d", "schema": {}, "kind": 1}),
                ]),
            ),
        ];
        for (label, result) in cases {
            assert!(parse_handshake(SCRIPT, &result).is_err(), "{label}");
        }
    }

    #[test]
    fn rejects_invalid_and_duplicate_tool_names() {
        let long_name = "a".repeat(MAX_TOOL_NAME_LEN + 1);
        let bad_names = ["", "1abc", "has-dash", "has space", "é", long_name.as_str()];
        for name in bad_names {
            let err = parse_handshake(SCRIPT, &handshake(vec![tool(name)])).unwrap_err();
            assert!(
                matches!(err, ScriptError::InvalidName { .. }),
                "{name}: {err}"
            );
        }
        let duplicate =
            parse_handshake(SCRIPT, &handshake(vec![tool("same"), tool("same")])).unwrap_err();
        assert!(matches!(duplicate, ScriptError::DuplicateTool { .. }));
    }

    #[test]
    fn validates_names() {
        assert!(is_valid_tool_name("search_2"));
        assert!(is_valid_tool_name("_private"));
        assert!(!is_valid_tool_name("2fast"));
        assert!(!is_valid_tool_name("with-dash"));
        assert!(is_valid_script_name("my-plugin.v2"));
        assert!(!is_valid_script_name(""));
        assert!(!is_valid_script_name("has space"));
        assert!(is_valid_env_name("NIGIRI2"));
        assert!(is_valid_env_name("_X"));
        assert!(!is_valid_env_name("2X"));
        assert!(!is_valid_env_name("A-B"));
    }

    #[test]
    fn parses_tool_and_run_results() {
        let plain = parse_tool_result(SCRIPT, "search", &json!("text")).unwrap();
        assert_eq!(
            plain,
            ScriptRunOutput {
                text: "text".to_owned(),
                is_error: false
            }
        );
        let object = parse_tool_result(SCRIPT, "search", &json!({"output": "text"})).unwrap();
        assert_eq!(object.text, "text");
        assert!(!object.is_error);
        let failing = parse_tool_result(
            SCRIPT,
            "search",
            &json!({"output": "bad", "is_error": true}),
        )
        .unwrap();
        assert_eq!(
            failing,
            ScriptRunOutput {
                text: "bad".to_owned(),
                is_error: true
            }
        );
        let run = parse_run_result(SCRIPT, &json!({"output": "ran", "is_error": true})).unwrap();
        assert_eq!(
            run,
            ScriptRunOutput {
                text: "ran".to_owned(),
                is_error: true
            }
        );
    }

    #[test]
    fn rejects_invalid_result_shapes() {
        let cases = [
            json!(42),
            json!(null),
            json!(["text"]),
            json!({}),
            json!({"output": 1}),
            json!({"output": "x", "is_error": "yes"}),
        ];
        for value in cases {
            let err = parse_tool_result(SCRIPT, "search", &value).unwrap_err();
            let message = err.to_string();
            assert!(message.contains(SCRIPT), "{message}");
            assert!(message.contains("search"), "{message}");
            assert!(
                matches!(err, ScriptError::InvalidResult { .. }),
                "{message}"
            );
            let run_err = parse_run_result(SCRIPT, &value).unwrap_err();
            assert!(matches!(run_err, ScriptError::InvalidRunResult { .. }));
        }
    }

    #[tokio::test]
    async fn discards_oversized_stderr_lines_until_the_newline() {
        let data = b"one\r\ntwo\n123456789\n";
        let mut reader = data.as_slice();
        let mut lines = LineReader::new();
        assert_eq!(
            lines
                .read(&mut reader, 8, LineOverflow::Discard)
                .await
                .unwrap(),
            LineRead::Line("one".to_owned())
        );
        assert_eq!(
            lines
                .read(&mut reader, 8, LineOverflow::Discard)
                .await
                .unwrap(),
            LineRead::Line("two".to_owned())
        );
        assert_eq!(
            lines
                .read(&mut reader, 8, LineOverflow::Discard)
                .await
                .unwrap(),
            LineRead::TooLong
        );
        assert_eq!(
            lines
                .read(&mut reader, 8, LineOverflow::Discard)
                .await
                .unwrap(),
            LineRead::Eof
        );
    }

    #[tokio::test]
    async fn rejects_oversized_stdout_without_waiting_for_a_newline() {
        const LIMIT: usize = 8;
        let (mut writer, reader) = tokio::io::duplex(LIMIT * 2);
        writer.write_all(&[b'x'; LIMIT + 1]).await.unwrap();
        let mut reader = tokio::io::BufReader::new(reader);
        let mut lines = LineReader::new();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            lines.read(&mut reader, LIMIT, LineOverflow::Reject),
        )
        .await
        .expect("overflow must not wait for the newline")
        .unwrap();
        assert_eq!(result, LineRead::TooLong);
        drop(writer);
    }

    #[tokio::test]
    async fn reads_final_line_without_newline_and_invalid_utf8() {
        let mut reader: &[u8] = b"tail";
        let mut lines = LineReader::new();
        assert_eq!(
            lines
                .read(&mut reader, 64, LineOverflow::Reject)
                .await
                .unwrap(),
            LineRead::Line("tail".to_owned())
        );
        assert_eq!(
            lines
                .read(&mut reader, 64, LineOverflow::Reject)
                .await
                .unwrap(),
            LineRead::Eof
        );

        let mut reader: &[u8] = b"\xff\n";
        assert_eq!(
            lines
                .read(&mut reader, 64, LineOverflow::Reject)
                .await
                .unwrap(),
            LineRead::InvalidUtf8
        );
    }
}
