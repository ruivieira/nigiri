use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nigiri_agent::ToolOutput;
use nigiri_agent::tools::schema::validate;
use nigiri_agent::tools::{
    BoxFuture, Deadline, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError,
    PermissionScopes, Tool, ToolAudience, ToolContext, ToolInvocation, ToolReach, truncate_output,
};
use nigiri_config::Permission;
use serde_json::Value;

use crate::error::ScriptError;
use crate::protocol::{CallContext, ToolDefinition};
use crate::server::ScriptServer;

pub(crate) struct ScriptTool {
    server: Arc<ScriptServer>,
    definition: Arc<ToolDefinition>,
}

impl ScriptTool {
    pub(crate) fn new(server: Arc<ScriptServer>, definition: Arc<ToolDefinition>) -> Self {
        Self { server, definition }
    }
}

impl Tool for ScriptTool {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        Cow::Borrowed(&self.definition.description)
    }

    fn schema(&self) -> Value {
        self.definition.schema.clone()
    }

    fn audience(&self) -> ToolAudience {
        ToolAudience::default()
    }

    fn tool_kind(&self) -> Option<&str> {
        self.definition.kind.as_deref()
    }

    fn reach(&self) -> Option<ToolReach> {
        Some(ToolReach::Capability {
            permission: Permission::Run,
            prompted: true,
        })
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let validated = validate(self.definition.parsed, input.clone())?;
        Ok(Box::new(ScriptToolInvocation {
            server: Arc::clone(&self.server),
            definition: Arc::clone(&self.definition),
            input: validated,
        }))
    }
}

struct ScriptToolInvocation {
    server: Arc<ScriptServer>,
    definition: Arc<ToolDefinition>,
    input: Value,
}

impl ToolInvocation for ScriptToolInvocation {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(self.definition.name.clone()))
    }

    fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
        let scope = self.server.command_line().to_owned();
        Box::pin(std::future::ready(Some(PermissionScopes::single(scope))))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let server = self.server;
        let tool = self.definition.name.clone();
        let input = self.input;
        Box::pin(async move {
            let timeout = match effective_timeout(&ctx.deadline, server.timeout()) {
                Ok(timeout) => timeout,
                Err(message) => return Err(tool_failure(server.name(), &tool, message)).into(),
            };
            let context = CallContext {
                session_id: ctx.session_id.as_ref().map(ToString::to_string),
                tool_use_id: ctx.tool_use_id.clone(),
            };
            match server
                .call_tool(&tool, input, context, timeout, Some(&ctx.cancel))
                .await
            {
                Ok(output) => {
                    let text = truncate_output(
                        output.text,
                        ctx.config.max_output_lines,
                        ctx.config.max_output_bytes,
                    );
                    if output.is_error {
                        Err(tool_failure(server.name(), &tool, text)).into()
                    } else {
                        Ok(ToolOutput::Plain(text.into())).into()
                    }
                }
                Err(error) => {
                    let error = match error {
                        ScriptError::Remote { script, message } => ScriptError::Remote {
                            script,
                            message: truncate_output(
                                message,
                                ctx.config.max_output_lines,
                                ctx.config.max_output_bytes,
                            ),
                        },
                        other => other,
                    };
                    Err(error.tool_message(server.name(), &tool)).into()
                }
            }
        })
    }
}

fn effective_timeout(
    deadline: &Deadline,
    limit: Option<Duration>,
) -> Result<Option<Duration>, String> {
    if limit.is_none() && deadline.at().is_none() {
        return Ok(None);
    }
    let requested_secs = limit.map_or(u64::MAX, |duration| duration.as_secs().max(1));
    let capped_secs = deadline.cap_timeout(requested_secs)?;
    let mut effective = limit.unwrap_or_else(|| Duration::from_secs(capped_secs));
    if let Some(at) = deadline.at() {
        effective = effective.min(at.saturating_duration_since(Instant::now()));
    }
    Ok(Some(effective))
}

fn tool_failure(script: &str, tool: &str, message: impl AsRef<str>) -> String {
    format!("script {script} tool '{tool}': {}", message.as_ref())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use nigiri_agent::cancel::CancelToken;
    use nigiri_agent::tools::cli_tool_ctx;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::time::timeout;

    use super::*;
    use crate::server::ScriptSpec;

    const SCRIPT_NAME: &str = "demotool";
    const WAIT: Duration = Duration::from_secs(5);
    const SHORT_TIMEOUT: Duration = Duration::from_millis(150);

    const ECHO_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"echo","description":"Echo tool","schema":{"type":"object","properties":{"q":{"type":"string"},"lines":{"type":"boolean"}},"required":["q"],"additionalProperties":false},"kind":"execute"}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *'"lines":true'*)
          printf '{"id":%s,"result":{"output":"a\\nb\\nc\\nd","is_error":false}}\n' "$id"
          ;;
        *)
          q=$(printf '%s\n' "$line" | sed -n 's/.*"q":"\([^"]*\)".*/\1/p')
          printf '{"id":%s,"result":{"output":"q=%s","is_error":false}}\n' "$id" "$q"
          ;;
      esac
      ;;
  esac
done
"##;

    const BLOCK_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"block","description":"Blocks","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *)
      if [ -n "$MARKER" ]; then : > "$MARKER"; fi
      IFS= read -r _
      ;;
  esac
done
"##;

    const REMOTE_ERROR_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"remote_error","description":"Remote error","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"id":%s,"error":"l1\\nl2\\nl3\\nl4"}\n' "$id"
      ;;
  esac
done
"##;

    fn echo_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "q": {"type": "string"},
                "lines": {"type": "boolean"}
            },
            "required": ["q"],
            "additionalProperties": false
        })
    }

    fn fixture(body: &str) -> (TempDir, ScriptSpec, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("script.sh");
        fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write script");
        let pid_file = dir.path().join("marker");
        let spec = ScriptSpec {
            name: Arc::from(SCRIPT_NAME),
            command: "sh".to_owned(),
            args: vec![path.to_string_lossy().into_owned()],
            cwd: None,
            env: Vec::new(),
            timeout: Some(Duration::from_secs(5)),
            startup_timeout: WAIT,
        };
        (dir, spec, pid_file)
    }

    async fn spawn_echo() -> (TempDir, Arc<ScriptServer>) {
        let (dir, spec, _) = fixture(ECHO_BODY);
        let server = ScriptServer::spawn(spec).await.expect("script starts");
        (dir, server)
    }

    async fn spawn_block(
        timeout: Option<Duration>,
        marker: Option<&Path>,
    ) -> (TempDir, Arc<ScriptServer>) {
        let (dir, mut spec, _) = fixture(BLOCK_BODY);
        spec.timeout = timeout;
        if let Some(marker) = marker {
            spec.env
                .push(("MARKER".to_owned(), marker.to_string_lossy().into_owned()));
        }
        let server = ScriptServer::spawn(spec).await.expect("script starts");
        (dir, server)
    }

    fn tool_named(server: &Arc<ScriptServer>, name: &str) -> Arc<dyn Tool> {
        server
            .tools()
            .into_iter()
            .find(|tool| tool.name() == name)
            .expect("tool present")
    }

    fn output_text(output: ToolOutput) -> String {
        match output {
            ToolOutput::Plain(text) => text.text,
            other => panic!("unexpected output {other:?}"),
        }
    }

    async fn wait_for_file(path: &Path) {
        let waiting = async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(WAIT, waiting).await.expect("marker file appears");
    }

    #[tokio::test]
    async fn exposes_metadata_and_permission_scope() {
        let (_dir, server) = spawn_echo().await;
        let tool = tool_named(&server, "echo");
        assert_eq!(tool.name(), "echo");
        let ctx = DescriptionContext {
            filter: &nigiri_agent::tools::ToolFilter::default(),
            audience: ToolAudience::default(),
            workflow: false,
            mcp: false,
        };
        assert_eq!(tool.description(&ctx), "Echo tool");
        assert_eq!(tool.schema(), echo_schema());
        assert_eq!(tool.audience(), ToolAudience::default());
        assert_eq!(tool.tool_kind(), Some("execute"));
        assert_eq!(
            tool.reach(),
            Some(ToolReach::Capability {
                permission: Permission::Run,
                prompted: true
            })
        );
        let invocation = tool.parse(&json!({"q": "hi"})).expect("valid input");
        let header = invocation.start_header().await;
        assert_eq!(header.text(), "echo");
        let scopes = invocation
            .permission_scopes()
            .await
            .expect("permission scopes");
        assert_eq!(scopes.scopes, vec![server.command_line().to_owned()]);
        assert!(!scopes.force_prompt);
        server.shutdown();
    }

    #[tokio::test]
    async fn parse_rejects_schema_violations() {
        let (_dir, server) = spawn_echo().await;
        let tool = tool_named(&server, "echo");
        let cases = [
            json!({}),
            json!({"q": 7}),
            json!({"q": "ok", "lines": "not-a-bool"}),
        ];
        for input in cases {
            let error = match tool.parse(&input) {
                Ok(_) => panic!("invalid input accepted: {input}"),
                Err(error) => error,
            };
            assert!(!error.to_string().is_empty());
        }
        assert!(tool.parse(&json!({"q": "ok", "lines": true})).is_ok());
        server.shutdown();
    }

    #[tokio::test]
    async fn executes_and_truncates_output() {
        let (_dir, server) = spawn_echo().await;
        let tool = tool_named(&server, "echo");
        let ctx = cli_tool_ctx();

        let invocation = tool.parse(&json!({"q": "hi"})).unwrap();
        let result = invocation.execute(&ctx).await;
        assert_eq!(output_text(result.output.unwrap()), "q=hi");

        let mut limited_lines = cli_tool_ctx();
        limited_lines.config.max_output_lines = 2;
        let invocation = tool.parse(&json!({"q": "x", "lines": true})).unwrap();
        let result = invocation.execute(&limited_lines).await;
        let text = output_text(result.output.unwrap());
        assert!(text.starts_with("a\nb"), "{text}");
        assert!(text.ends_with("[truncated]"), "{text}");

        let mut limited_bytes = cli_tool_ctx();
        limited_bytes.config.max_output_bytes = 6;
        let invocation = tool.parse(&json!({"q": "x", "lines": true})).unwrap();
        let result = invocation.execute(&limited_bytes).await;
        let text = output_text(result.output.unwrap());
        assert!(text.ends_with("[truncated]"), "{text}");
        server.shutdown();
    }

    #[tokio::test]
    async fn truncates_remote_error_messages() {
        let (_dir, spec, _) = fixture(REMOTE_ERROR_BODY);
        let server = ScriptServer::spawn(spec).await.expect("script starts");
        let tool = tool_named(&server, "remote_error");
        let mut ctx = cli_tool_ctx();
        ctx.config.max_output_lines = 2;
        let invocation = tool.parse(&json!({})).unwrap();
        let error = invocation.execute(&ctx).await.output.unwrap_err();
        assert!(
            error.starts_with(&format!("script {SCRIPT_NAME} tool 'remote_error': l1\nl2")),
            "{error}"
        );
        assert!(error.ends_with("[truncated]"), "{error}");
        assert!(!error.contains("l4"), "{error}");
        server.shutdown();
    }

    #[tokio::test]
    async fn execute_timeout_names_script_and_tool() {
        let (_dir, server) = spawn_block(Some(SHORT_TIMEOUT), None).await;
        let tool = tool_named(&server, "block");
        let ctx = cli_tool_ctx();
        let invocation = tool.parse(&json!({})).unwrap();
        let error = invocation.execute(&ctx).await.output.unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains(SCRIPT_NAME), "{error}");
        assert!(error.contains("block"), "{error}");
        assert_eq!(server.pending_count(), 0);
        server.shutdown();
    }

    #[tokio::test]
    async fn deadline_caps_call_when_script_timeout_disabled() {
        let (_dir, server) = spawn_block(None, None).await;
        let tool = tool_named(&server, "block");
        let mut ctx = cli_tool_ctx();
        ctx.deadline = Deadline::after(SHORT_TIMEOUT);
        let invocation = tool.parse(&json!({})).unwrap();
        let error = invocation.execute(&ctx).await.output.unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(error.contains(SCRIPT_NAME), "{error}");
        assert!(error.contains("block"), "{error}");
        assert_eq!(server.pending_count(), 0);
        server.shutdown();
    }

    #[tokio::test]
    async fn cancellation_fails_call_and_clears_pending() {
        let marker = tempfile::tempdir().expect("tempdir");
        let marker_path = marker.path().join("called");
        let (_dir, server) = spawn_block(Some(Duration::from_secs(5)), Some(&marker_path)).await;
        let tool = tool_named(&server, "block");
        let (trigger, token) = CancelToken::new();
        let mut ctx = cli_tool_ctx();
        ctx.cancel = token;
        let invocation = tool.parse(&json!({})).unwrap();
        let execute = invocation.execute(&ctx);
        let cancel_ready = async move {
            wait_for_file(&marker_path).await;
            trigger.cancel();
        };
        let (result, ()) = tokio::join!(execute, cancel_ready);
        let error = result.output.unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(error.contains(SCRIPT_NAME), "{error}");
        assert!(error.contains("block"), "{error}");
        assert_eq!(server.pending_count(), 0);
        server.shutdown();
    }
}
