use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use nigiri_agent::ChildGuard;
use nigiri_agent::cancel::CancelToken;
use nigiri_agent::tools::Tool;
use nigiri_providers::strip_provider_keys;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::error::ScriptError;
use crate::protocol::{
    CallContext, EmptyParams, LineOverflow, LineRead, LineReader, MAX_LINE_BYTES,
    MAX_SCRIPT_NAME_LEN, MAX_STDERR_LINE_BYTES, METHOD_RUN, METHOD_TOOLS_CALL, METHOD_TOOLS_LIST,
    NIGIRI_ENV_PREFIX, ResponseBody, RunParams, ScriptRunOutput, ToolCallParams, ToolDefinition,
    encode_request, is_valid_env_name, is_valid_script_name, parse_handshake, parse_response,
    parse_run_result, parse_tool_result,
};
use crate::tool::ScriptTool;

const SCRIPT_NAME_ENV: &str = "NIGIRI_SCRIPT_NAME";
const VERSION_ENV: &str = "NIGIRI_VERSION";
const PROJECT_DIR_ENV: &str = "NIGIRI_PROJECT_DIR";
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct ScriptSpec {
    pub name: Arc<str>,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    pub startup_timeout: Duration,
}

impl ScriptSpec {
    pub fn command_line(&self) -> String {
        let mut line = self.command.clone();
        for arg in &self.args {
            line.push(' ');
            line.push_str(arg);
        }
        line
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSummary {
    pub name: String,
    pub tool_count: usize,
    pub error: Option<String>,
}

type PendingSender = oneshot::Sender<Result<ResponseBody, ScriptError>>;

struct Router {
    pending: HashMap<u64, PendingSender>,
    dead: Option<DeadReason>,
    next_id: u64,
}

#[derive(Clone, Debug)]
enum DeadReason {
    Exited,
    Shutdown,
    Protocol(String),
    Io(String),
}

impl DeadReason {
    fn to_error(&self, script: &str) -> ScriptError {
        match self {
            Self::Exited => ScriptError::Dead {
                script: script.to_owned(),
                reason: "process exited or closed stdout".to_owned(),
            },
            Self::Shutdown => ScriptError::Dead {
                script: script.to_owned(),
                reason: "script was shut down".to_owned(),
            },
            Self::Protocol(message) => ScriptError::Protocol {
                script: script.to_owned(),
                message: message.clone(),
            },
            Self::Io(message) => ScriptError::Dead {
                script: script.to_owned(),
                reason: format!("I/O error: {message}"),
            },
        }
    }
}

struct SharedState {
    name: Arc<str>,
    router: Mutex<Router>,
    writer: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    child_abort: Mutex<Option<AbortHandle>>,
    exit_notify: Notify,
}

impl SharedState {
    fn router(&self) -> MutexGuard<'_, Router> {
        self.router.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn kill_child(&self) {
        let guard = self
            .child_abort
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(guard) = guard {
            guard.abort();
        }
    }

    fn fail(&self, reason: DeadReason) -> ScriptError {
        let (pending, effective) = {
            let mut router = self.router();
            let effective = router.dead.get_or_insert(reason).clone();
            let pending: Vec<PendingSender> =
                router.pending.drain().map(|(_, sender)| sender).collect();
            (pending, effective)
        };
        for sender in pending {
            let _ = sender.send(Err(effective.to_error(&self.name)));
        }
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(writer);
        self.kill_child();
        effective.to_error(&self.name)
    }
}

struct PendingGuard {
    state: Arc<SharedState>,
    id: u64,
}

impl PendingGuard {
    fn new(state: &Arc<SharedState>, id: u64) -> Self {
        Self {
            state: Arc::clone(state),
            id,
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.state.router().pending.remove(&self.id);
    }
}

pub struct ScriptServer {
    command_line: String,
    timeout: Option<Duration>,
    definitions: Vec<Arc<ToolDefinition>>,
    state: Arc<SharedState>,
    tasks: Mutex<Vec<AbortOnDropHandle<()>>>,
}

impl ScriptServer {
    pub async fn spawn(spec: ScriptSpec) -> Result<Arc<Self>, ScriptError> {
        validate_spec(&spec)?;
        let script = spec.name.to_string();
        let command_line = spec.command_line();
        let project_dir = resolve_project_dir(&spec, &script)?;
        let std_command = build_command(&spec, &project_dir);
        let mut command = tokio::process::Command::from(std_command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|source| ScriptError::Spawn {
            script: script.clone(),
            command: spec.command.clone(),
            source,
        })?;
        let Some(stdin) = child.stdin.take() else {
            return Err(pipe_missing(&script, &spec.command, "stdin"));
        };
        let Some(stdout) = child.stdout.take() else {
            return Err(pipe_missing(&script, &spec.command, "stdout"));
        };
        let Some(stderr) = child.stderr.take() else {
            return Err(pipe_missing(&script, &spec.command, "stderr"));
        };
        let (writer, writer_rx) = mpsc::unbounded_channel();
        let state = Arc::new(SharedState {
            name: Arc::clone(&spec.name),
            router: Mutex::new(Router {
                pending: HashMap::new(),
                dead: None,
                next_id: 1,
            }),
            writer: Mutex::new(Some(writer)),
            child_abort: Mutex::new(None),
            exit_notify: Notify::new(),
        });
        let watcher = tokio::spawn(child_watch(Arc::clone(&state), ChildGuard::new(child)));
        *state
            .child_abort
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(watcher.abort_handle());
        let tasks = vec![
            AbortOnDropHandle::new(watcher),
            AbortOnDropHandle::new(tokio::spawn(reader_loop(Arc::clone(&state), stdout))),
            AbortOnDropHandle::new(tokio::spawn(writer_loop(
                Arc::clone(&state),
                stdin,
                writer_rx,
            ))),
            AbortOnDropHandle::new(tokio::spawn(stderr_loop(Arc::clone(&state), stderr))),
        ];

        let handshake = match request(
            &state,
            METHOD_TOOLS_LIST,
            &EmptyParams {},
            Some(spec.startup_timeout),
            None,
        )
        .await
        {
            Ok(ResponseBody::Result(value)) => parse_handshake(&script, &value)
                .map(|definitions| definitions.into_iter().map(Arc::new).collect::<Vec<_>>()),
            Ok(ResponseBody::Error(message)) => Err(ScriptError::Handshake {
                script: script.clone(),
                message: format!("script replied with error: {message}"),
            }),
            Err(ScriptError::Timeout { timeout, .. }) => Err(ScriptError::HandshakeTimeout {
                script: script.clone(),
                timeout,
            }),
            Err(err) => Err(ScriptError::Handshake {
                script: script.clone(),
                message: err.detail(),
            }),
        };
        let definitions = match handshake {
            Ok(definitions) => definitions,
            Err(err) => {
                state.fail(DeadReason::Shutdown);
                for task in &tasks {
                    task.abort();
                }
                return Err(err);
            }
        };
        Ok(Arc::new(Self {
            command_line,
            timeout: spec.timeout,
            definitions,
            state,
            tasks: Mutex::new(tasks),
        }))
    }

    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        self.definitions
            .iter()
            .map(|definition| {
                Arc::new(ScriptTool::new(Arc::clone(self), Arc::clone(definition))) as Arc<dyn Tool>
            })
            .collect()
    }

    pub fn tool_count(&self) -> usize {
        self.definitions.len()
    }

    pub fn name(&self) -> &str {
        self.state.name.as_ref()
    }

    pub fn command_line(&self) -> &str {
        &self.command_line
    }

    pub async fn run(&self, input: Value) -> Result<ScriptRunOutput, ScriptError> {
        let context = CallContext::default();
        let params = RunParams {
            input: &input,
            context: &context,
        };
        let body = request(&self.state, METHOD_RUN, &params, self.timeout, None).await?;
        match body {
            ResponseBody::Result(value) => parse_run_result(&self.state.name, &value),
            ResponseBody::Error(message) => Err(ScriptError::Remote {
                script: self.state.name.to_string(),
                message,
            }),
        }
    }

    pub(crate) async fn call_tool(
        &self,
        tool: &str,
        input: Value,
        context: CallContext,
        timeout: Option<Duration>,
        cancel: Option<&CancelToken>,
    ) -> Result<ScriptRunOutput, ScriptError> {
        let params = ToolCallParams {
            name: tool,
            input: &input,
            context: &context,
        };
        let body = request(&self.state, METHOD_TOOLS_CALL, &params, timeout, cancel).await?;
        match body {
            ResponseBody::Result(value) => parse_tool_result(&self.state.name, tool, &value),
            ResponseBody::Error(message) => Err(ScriptError::Remote {
                script: self.state.name.to_string(),
                message,
            }),
        }
    }

    pub(crate) fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    pub fn shutdown(&self) {
        self.state.fail(DeadReason::Shutdown);
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        for task in tasks {
            task.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.state.router().pending.len()
    }
}

impl Drop for ScriptServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn request<P: Serialize>(
    state: &Arc<SharedState>,
    method: &'static str,
    params: &P,
    timeout: Option<Duration>,
    cancel: Option<&CancelToken>,
) -> Result<ResponseBody, ScriptError> {
    if let Some(cancel) = cancel
        && cancel.is_cancelled()
    {
        return Err(ScriptError::Cancelled {
            script: state.name.to_string(),
        });
    }
    let (sender, reply_rx) = oneshot::channel();
    let id = {
        let mut router = state.router();
        if let Some(dead) = &router.dead {
            return Err(dead.to_error(&state.name));
        }
        let id = router.next_id;
        router.next_id += 1;
        router.pending.insert(id, sender);
        id
    };
    let _guard = PendingGuard::new(state, id);
    let line = encode_request(id, method, params).map_err(|err| ScriptError::Protocol {
        script: state.name.to_string(),
        message: format!("failed to encode request: {err}"),
    })?;
    let sent = state
        .writer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|writer| writer.send(line).is_ok());
    if !sent {
        return Err(state.fail(DeadReason::Io(
            "request writer stopped unexpectedly".to_owned(),
        )));
    }
    let script = state.name.to_string();
    let reply_script = script.clone();
    let reply = async move {
        match reply_rx.await {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(ScriptError::Dead {
                script: reply_script,
                reason: "request was dropped".to_owned(),
            }),
        }
    };
    match (timeout, cancel) {
        (Some(limit), Some(cancel)) => {
            tokio::select! {
                result = reply => result,
                () = cancel.cancelled() => Err(ScriptError::Cancelled { script: script.clone() }),
                () = tokio::time::sleep(limit) => Err(ScriptError::Timeout { script: script.clone(), timeout: limit }),
            }
        }
        (Some(limit), None) => {
            tokio::select! {
                result = reply => result,
                () = tokio::time::sleep(limit) => Err(ScriptError::Timeout { script: script.clone(), timeout: limit }),
            }
        }
        (None, Some(cancel)) => {
            tokio::select! {
                result = reply => result,
                () = cancel.cancelled() => Err(ScriptError::Cancelled { script: script.clone() }),
            }
        }
        (None, None) => reply.await,
    }
}

async fn child_watch(state: Arc<SharedState>, mut child: ChildGuard) {
    match child.status().await {
        Ok(status) => debug!(
            script = state.name.as_ref(),
            ?status,
            "script process exited"
        ),
        Err(err) => debug!(
            script = state.name.as_ref(),
            %err,
            "waiting for script process failed"
        ),
    }
    child.kill_process_group();
    state.exit_notify.notify_one();
}

async fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let mut future = pin!(future);
    poll_fn(|cx| {
        Poll::Ready(match future.as_mut().poll(cx) {
            Poll::Ready(output) => Some(output),
            Poll::Pending => None,
        })
    })
    .await
}

fn read_line_result(result: io::Result<LineRead>) -> Result<String, DeadReason> {
    match result {
        Ok(LineRead::Line(line)) => Ok(line),
        Ok(LineRead::Eof) => Err(DeadReason::Exited),
        Ok(LineRead::TooLong) => Err(DeadReason::Protocol(format!(
            "response line exceeds {MAX_LINE_BYTES} bytes"
        ))),
        Ok(LineRead::InvalidUtf8) => Err(DeadReason::Protocol(
            "response line is not valid UTF-8".to_owned(),
        )),
        Err(err) => Err(DeadReason::Io(format!("failed to read stdout: {err}"))),
    }
}

fn handle_response_line(state: &SharedState, line: &str) -> Result<(), DeadReason> {
    let response = parse_response(line).map_err(DeadReason::Protocol)?;
    let sender = state.router().pending.remove(&response.id);
    match sender {
        Some(sender) => {
            let _ = sender.send(Ok(response.body));
        }
        None => debug!(
            script = state.name.as_ref(),
            id = response.id,
            "ignoring response for unknown or expired request"
        ),
    }
    Ok(())
}

async fn drain_stdout(
    state: &SharedState,
    reader: &mut BufReader<ChildStdout>,
    lines: &mut LineReader,
) -> DeadReason {
    loop {
        let Some(result) =
            poll_once(lines.read(reader, MAX_LINE_BYTES, LineOverflow::Reject)).await
        else {
            return DeadReason::Exited;
        };
        match read_line_result(result) {
            Ok(line) => {
                if let Err(reason) = handle_response_line(state, &line) {
                    return reason;
                }
            }
            Err(reason) => return reason,
        }
    }
}

async fn reader_loop(state: Arc<SharedState>, stdout: ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut lines = LineReader::new();
    loop {
        let step = {
            let read = lines.read(&mut reader, MAX_LINE_BYTES, LineOverflow::Reject);
            tokio::select! {
                biased;
                () = state.exit_notify.notified() => None,
                result = read => Some(result),
            }
        };
        let Some(result) = step else {
            let reason = drain_stdout(&state, &mut reader, &mut lines).await;
            state.fail(reason);
            return;
        };
        let line = match read_line_result(result) {
            Ok(line) => line,
            Err(reason) => {
                state.fail(reason);
                return;
            }
        };
        if let Err(reason) = handle_response_line(&state, &line) {
            state.fail(reason);
            return;
        }
    }
}

async fn writer_loop(
    state: Arc<SharedState>,
    mut stdin: ChildStdin,
    mut lines: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(line) = lines.recv().await {
        let written = async {
            stdin.write_all(&line).await?;
            stdin.flush().await
        }
        .await;
        if let Err(err) = written {
            state.fail(DeadReason::Io(format!("failed to write request: {err}")));
            return;
        }
    }
}

async fn stderr_loop(state: Arc<SharedState>, stderr: ChildStderr) {
    let mut reader = BufReader::new(stderr);
    let mut lines = LineReader::new();
    loop {
        match lines
            .read(&mut reader, MAX_STDERR_LINE_BYTES, LineOverflow::Discard)
            .await
        {
            Ok(LineRead::Line(line)) => {
                let line = line.trim();
                if !line.is_empty() {
                    warn!(script = state.name.as_ref(), "{line}");
                }
            }
            Ok(LineRead::TooLong) => {
                warn!(
                    script = state.name.as_ref(),
                    limit = MAX_STDERR_LINE_BYTES,
                    "discarded oversized stderr line"
                );
            }
            Ok(LineRead::InvalidUtf8) => {
                warn!(
                    script = state.name.as_ref(),
                    "discarded non-UTF-8 stderr line"
                );
            }
            Ok(LineRead::Eof) => return,
            Err(err) => {
                debug!(script = state.name.as_ref(), %err, "stderr reader stopped");
                return;
            }
        }
    }
}

fn validate_spec(spec: &ScriptSpec) -> Result<(), ScriptError> {
    let script = spec.name.to_string();
    if !is_valid_script_name(&spec.name) {
        return Err(ScriptError::InvalidSpec {
            script,
            message: format!(
                "name '{}' must match [A-Za-z0-9_.-]+ and be at most {MAX_SCRIPT_NAME_LEN} characters",
                spec.name
            ),
        });
    }
    if spec.command.trim().is_empty() {
        return Err(ScriptError::InvalidSpec {
            script,
            message: "command must not be empty".to_owned(),
        });
    }
    for (name, _) in &spec.env {
        if name.starts_with(NIGIRI_ENV_PREFIX) {
            return Err(ScriptError::InvalidEnv {
                script: script.clone(),
                name: name.clone(),
                reason: format!("names starting with {NIGIRI_ENV_PREFIX} are reserved"),
            });
        }
        if !is_valid_env_name(name) {
            return Err(ScriptError::InvalidEnv {
                script: script.clone(),
                name: name.clone(),
                reason: "name must match [A-Za-z_][A-Za-z0-9_]*".to_owned(),
            });
        }
    }
    Ok(())
}

fn resolve_project_dir(spec: &ScriptSpec, script: &str) -> Result<PathBuf, ScriptError> {
    let current = std::env::current_dir().map_err(|source| ScriptError::Spawn {
        script: script.to_owned(),
        command: spec.command.clone(),
        source,
    })?;
    Ok(match &spec.cwd {
        Some(cwd) => current.join(cwd),
        None => current,
    })
}

fn build_command(spec: &ScriptSpec, project_dir: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(&spec.command);
    command.args(&spec.args);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    strip_provider_keys(&mut command);
    for (name, value) in &spec.env {
        command.env(name, value);
    }
    command.env(SCRIPT_NAME_ENV, spec.name.as_ref());
    command.env(VERSION_ENV, VERSION);
    command.env(PROJECT_DIR_ENV, project_dir);
    #[cfg(unix)]
    {
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
    }
    command
}

fn pipe_missing(script: &str, command: &str, pipe: &str) -> ScriptError {
    ScriptError::Spawn {
        script: script.to_owned(),
        command: command.to_owned(),
        source: std::io::Error::other(format!("{pipe} pipe missing")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use nigiri_agent::ToolOutput;
    use nigiri_agent::tools::ToolContext;
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;

    const SCRIPT_NAME: &str = "demo";
    const WAIT: Duration = Duration::from_secs(5);
    const SHORT_TIMEOUT: Duration = Duration::from_millis(150);

    const COUNT_BODY: &str = r##"count=0
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"count","description":"Count calls","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      count=$((count + 1))
      printf '{"id":%s,"result":"count:%s"}\n' "$id" "$count"
      ;;
  esac
done
"##;

    const SHAPES_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"plain","description":"Plain result","schema":{"type":"object"}},{"name":"object","description":"Object result","schema":{"type":"object"}},{"name":"failing","description":"Failing result","schema":{"type":"object"}},{"name":"remote","description":"Remote error","schema":{"type":"object"}},{"name":"shape","description":"Bad shape","schema":{"type":"object"}},{"name":"lines","description":"Many lines","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      tool=$(printf '%s\n' "$line" | sed -n 's/.*"name":"\([A-Za-z_][A-Za-z0-9_]*\)".*/\1/p')
      case "$tool" in
        plain) printf '{"id":%s,"result":"plain text"}\n' "$id" ;;
        object) printf '{"id":%s,"result":{"output":"object text","is_error":false}}\n' "$id" ;;
        failing) printf '{"id":%s,"result":{"output":"tool failed badly","is_error":true}}\n' "$id" ;;
        remote) printf '{"id":%s,"error":"remote failure"}\n' "$id" ;;
        shape) printf '{"id":%s,"result":42}\n' "$id" ;;
        lines) printf '{"id":%s,"result":"l1\\nl2\\nl3\\nl4"}\n' "$id" ;;
      esac
      ;;
  esac
done
"##;

    const CONTEXT_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"context","description":"Echo context","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      session=$(printf '%s\n' "$line" | sed -n 's/.*"session_id":"\([^"]*\)".*/\1/p')
      use_id=$(printf '%s\n' "$line" | sed -n 's/.*"tool_use_id":"\([^"]*\)".*/\1/p')
      printf '{"id":%s,"result":"session=%s tool=%s"}\n' "$id" "$session" "$use_id"
      ;;
  esac
done
"##;

    const RUN_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[]}}\n' "$id"
      ;;
    *'"method":"run"'*)
      case "$line" in
        *'"fail":true'*) printf '{"id":%s,"result":{"output":"run failed","is_error":true}}\n' "$id" ;;
        *'"error":true'*) printf '{"id":%s,"error":"run unsupported"}\n' "$id" ;;
        *'"context":{"session_id":null,"tool_use_id":null}'*) printf '{"id":%s,"result":"null context"}\n' "$id" ;;
        *) printf '{"id":%s,"result":"run ok"}\n' "$id" ;;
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

    const SILENT_BODY: &str = r##"while IFS= read -r _; do :; done
"##;

    const WRONG_PROTOCOL_BODY: &str = r##"echo $$ > "$PID_FILE"
IFS= read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"result":{"protocol":2,"tools":[]}}\n' "$id"
while IFS= read -r _; do :; done
"##;

    const EXIT_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"die","description":"Exits","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      exit 0
      ;;
  esac
done
"##;

    const HELPER_EXIT_BODY: &str = r##"sleep 60 &
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"exit_with_helper","description":"Exits with a helper","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"id":%s,"result":"final reply"}\n' "$id"
      exit 0
      ;;
  esac
done
"##;

    const INVALID_JSON_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"bad","description":"Bad JSON","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf 'not json\n'
      ;;
  esac
done
"##;

    const ENV_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"env","description":"Echo env","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"id":%s,"result":"%s|%s|%s|%s"}\n' "$id" "$NIGIRI_SCRIPT_NAME" "$NIGIRI_PROJECT_DIR" "$NIGIRI_VERSION" "$CUSTOM_ENV"
      ;;
  esac
done
"##;

    const PROVIDER_ENV_BODY: &str = r##"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"provider_env","description":"Echo provider env","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"id":%s,"result":"%s"}\n' "$id" "$ANTHROPIC_API_KEY"
      ;;
  esac
done
"##;

    const PID_BODY: &str = r##"echo $$ > "$PID_FILE"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/list"'*)
      printf '{"id":%s,"result":{"protocol":1,"tools":[{"name":"ping","description":"Ping","schema":{"type":"object"}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"id":%s,"result":"pong"}\n' "$id"
      ;;
  esac
done
"##;

    struct Fixture {
        dir: TempDir,
        spec: ScriptSpec,
    }

    impl Fixture {
        fn script(body: &str) -> Self {
            Self::named(SCRIPT_NAME, body)
        }

        fn named(name: &str, body: &str) -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("script.sh");
            fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write script");
            let spec = ScriptSpec {
                name: Arc::from(name),
                command: "sh".to_owned(),
                args: vec![path.to_string_lossy().into_owned()],
                cwd: None,
                env: Vec::new(),
                timeout: Some(Duration::from_secs(5)),
                startup_timeout: WAIT,
            };
            Self { dir, spec }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn env(mut self, name: &str, value: impl Into<String>) -> Self {
            self.spec.env.push((name.to_owned(), value.into()));
            self
        }

        fn timeout(mut self, timeout: Option<Duration>) -> Self {
            self.spec.timeout = timeout;
            self
        }

        fn startup_timeout(mut self, timeout: Duration) -> Self {
            self.spec.startup_timeout = timeout;
            self
        }

        async fn spawn(self) -> (TempDir, Arc<ScriptServer>) {
            let server = ScriptServer::spawn(self.spec)
                .await
                .expect("script should start");
            (self.dir, server)
        }
    }

    fn find_tool(server: &Arc<ScriptServer>, name: &str) -> Arc<dyn Tool> {
        server
            .tools()
            .into_iter()
            .find(|tool| tool.name() == name)
            .expect("tool present")
    }

    async fn run_tool_with(
        server: &Arc<ScriptServer>,
        name: &str,
        input: Value,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        let tool = find_tool(server, name);
        let invocation = tool.parse(&input).map_err(|err| err.to_string())?;
        match invocation.execute(ctx).await.output {
            Ok(ToolOutput::Plain(text)) => Ok(text.text),
            Ok(other) => panic!("unexpected output {other:?}"),
            Err(message) => Err(message),
        }
    }

    async fn run_tool(
        server: &Arc<ScriptServer>,
        name: &str,
        input: Value,
    ) -> Result<String, String> {
        let ctx = nigiri_agent::tools::cli_tool_ctx();
        run_tool_with(server, name, input, &ctx).await
    }

    fn read_pid(path: &Path) -> i32 {
        fs::read_to_string(path)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid")
    }

    fn process_alive(pid: i32) -> bool {
        let pid = Pid::from_raw(pid).expect("valid pid");
        test_kill_process(pid).is_ok()
    }

    async fn wait_reaped(pid: i32) {
        let pid = Pid::from_raw(pid).expect("valid pid");
        let reaped = async {
            while test_kill_process(pid) != Err(Errno::SRCH) {
                yield_now().await;
            }
        };
        timeout(WAIT, reaped).await.expect("child reaped");
    }

    async fn wait_tasks_stopped(server: &Arc<ScriptServer>) {
        let stopped = async {
            while Arc::strong_count(&server.state) > 1 {
                yield_now().await;
            }
        };
        timeout(WAIT, stopped)
            .await
            .expect("script tasks stopped after death");
    }

    fn expect_error<T>(result: Result<T, ScriptError>, message: &str) -> ScriptError {
        match result {
            Ok(_) => panic!("{message}"),
            Err(error) => error,
        }
    }

    fn bare_spec(name: &str) -> ScriptSpec {
        ScriptSpec {
            name: Arc::from(name),
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), "exit 0".to_owned()],
            cwd: None,
            env: Vec::new(),
            timeout: Some(Duration::from_secs(1)),
            startup_timeout: Duration::from_secs(1),
        }
    }

    #[tokio::test]
    async fn persistent_process_reuses_child() {
        let (_dir, server) = Fixture::script(COUNT_BODY).spawn().await;
        assert_eq!(server.tool_count(), 1);
        assert_eq!(
            run_tool(&server, "count", json!({})).await.unwrap(),
            "count:1"
        );
        assert_eq!(
            run_tool(&server, "count", json!({})).await.unwrap(),
            "count:2"
        );
        server.shutdown();
    }

    #[tokio::test]
    async fn exposes_multiple_tools_and_result_shapes() {
        let (_dir, server) = Fixture::script(SHAPES_BODY).spawn().await;
        let names: Vec<String> = server
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        assert_eq!(
            names,
            ["plain", "object", "failing", "remote", "shape", "lines"]
        );
        assert_eq!(server.tool_count(), names.len());
        assert_eq!(
            run_tool(&server, "plain", json!({})).await.unwrap(),
            "plain text"
        );
        assert_eq!(
            run_tool(&server, "object", json!({})).await.unwrap(),
            "object text"
        );

        let failing = run_tool(&server, "failing", json!({})).await.unwrap_err();
        assert!(failing.contains("tool failed badly"), "{failing}");
        assert!(failing.contains(SCRIPT_NAME), "{failing}");
        assert!(failing.contains("failing"), "{failing}");

        let remote = run_tool(&server, "remote", json!({})).await.unwrap_err();
        assert!(remote.contains("remote failure"), "{remote}");
        assert!(remote.contains(SCRIPT_NAME), "{remote}");
        assert!(remote.contains("remote"), "{remote}");

        let shape = run_tool(&server, "shape", json!({})).await.unwrap_err();
        assert!(shape.contains("invalid result"), "{shape}");
        assert!(shape.contains(SCRIPT_NAME), "{shape}");
        assert!(shape.contains("shape"), "{shape}");

        let output = run_tool(&server, "lines", json!({})).await.unwrap();
        assert_eq!(output, "l1\nl2\nl3\nl4");
        server.shutdown();
    }

    #[tokio::test]
    async fn sends_session_and_tool_context() {
        let (_dir, server) = Fixture::script(CONTEXT_BODY).spawn().await;
        let mut ctx = nigiri_agent::tools::cli_tool_ctx();
        let session = nigiri_storage::id::SessionRef::generate();
        let expected_session = session.to_string();
        ctx.session_id = Some(session);
        ctx.tool_use_id = Some("call-42".to_owned());
        let output = run_tool_with(&server, "context", json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(output, format!("session={expected_session} tool=call-42"));
        server.shutdown();
    }

    #[tokio::test]
    async fn exports_script_environment_and_project_dir() {
        let mut fixture = Fixture::script(ENV_BODY).env("CUSTOM_ENV", "custom-value");
        let cwd = fixture.dir.path().to_path_buf();
        let expected_dir = cwd.display().to_string();
        fixture.spec.cwd = Some(cwd);
        let (_dir, server) = fixture.spawn().await;
        let output = run_tool(&server, "env", json!({})).await.unwrap();
        assert_eq!(
            output,
            format!(
                "{SCRIPT_NAME}|{expected_dir}|{}|custom-value",
                env!("CARGO_PKG_VERSION")
            )
        );
        server.shutdown();
    }

    #[tokio::test]
    async fn explicit_env_grant_survives_provider_key_strip() {
        let granted = "granted-anthropic-key";
        let fixture = Fixture::script(PROVIDER_ENV_BODY).env("ANTHROPIC_API_KEY", granted);
        let (_dir, server) = fixture.spawn().await;
        assert_eq!(
            run_tool(&server, "provider_env", json!({})).await.unwrap(),
            granted
        );
        server.shutdown();
    }

    #[tokio::test]
    async fn run_method_returns_output_and_errors() {
        let (_dir, server) = Fixture::script(RUN_BODY).spawn().await;
        assert_eq!(
            server.run(json!({})).await.unwrap(),
            ScriptRunOutput {
                text: "null context".to_owned(),
                is_error: false
            }
        );
        assert_eq!(
            server.run(json!({"fail": true})).await.unwrap(),
            ScriptRunOutput {
                text: "run failed".to_owned(),
                is_error: true
            }
        );
        let error = expect_error(server.run(json!({"error": true})).await, "run should fail");
        assert!(matches!(error, ScriptError::Remote { .. }), "{error}");
        assert!(error.to_string().contains("run unsupported"), "{error}");
        server.shutdown();
    }

    #[tokio::test]
    async fn times_out_blocked_request() {
        let (_dir, server) = Fixture::script(BLOCK_BODY)
            .timeout(Some(SHORT_TIMEOUT))
            .spawn()
            .await;
        let error = expect_error(server.run(json!({})).await, "run times out");
        assert!(matches!(error, ScriptError::Timeout { .. }), "{error}");
        assert_eq!(server.pending_count(), 0);
        server.shutdown();
    }

    #[tokio::test]
    async fn handshake_timeout_reports_error() {
        let fixture = Fixture::script(SILENT_BODY).startup_timeout(SHORT_TIMEOUT);
        let error = expect_error(
            ScriptServer::spawn(fixture.spec.clone()).await,
            "handshake times out",
        );
        assert!(
            matches!(error, ScriptError::HandshakeTimeout { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("handshake timed out"), "{error}");
        assert!(error.to_string().contains(SCRIPT_NAME), "{error}");
    }

    #[tokio::test]
    async fn handshake_protocol_error_kills_child() {
        let mut fixture = Fixture::named(SCRIPT_NAME, WRONG_PROTOCOL_BODY);
        let pid_file = fixture.path("pid");
        fixture.spec.env.push((
            "PID_FILE".to_owned(),
            pid_file.to_string_lossy().into_owned(),
        ));
        let error = expect_error(
            ScriptServer::spawn(fixture.spec.clone()).await,
            "handshake fails",
        );
        assert!(matches!(error, ScriptError::Handshake { .. }), "{error}");
        assert!(error.to_string().contains("protocol"), "{error}");
        assert!(error.to_string().contains(SCRIPT_NAME), "{error}");
        let pid = read_pid(&pid_file);
        wait_reaped(pid).await;
    }

    #[tokio::test]
    async fn invalid_json_response_fails_pending_and_marks_dead() {
        let (_dir, server) = Fixture::script(INVALID_JSON_BODY).spawn().await;
        let error = run_tool(&server, "bad", json!({})).await.unwrap_err();
        assert!(error.contains("invalid JSON"), "{error}");
        assert!(error.contains(SCRIPT_NAME), "{error}");
        assert!(error.contains("bad"), "{error}");
        assert_eq!(server.pending_count(), 0);

        let after = run_tool(&server, "bad", json!({})).await.unwrap_err();
        assert!(after.contains("protocol error"), "{after}");
        assert_eq!(server.pending_count(), 0);
        server.shutdown();
    }

    #[tokio::test]
    async fn process_exit_mid_call_fails_pending() {
        let (_dir, server) = Fixture::script(EXIT_BODY).spawn().await;
        let error = run_tool(&server, "die", json!({})).await.unwrap_err();
        assert!(
            error.contains("exited") || error.contains("closed"),
            "{error}"
        );
        assert!(error.contains(SCRIPT_NAME), "{error}");
        assert!(error.contains("die"), "{error}");
        assert_eq!(server.pending_count(), 0);

        let after = run_tool(&server, "die", json!({})).await.unwrap_err();
        assert!(
            after.contains("exited") || after.contains("closed"),
            "{after}"
        );
        server.shutdown();
    }

    #[tokio::test]
    async fn direct_child_exit_keeps_buffered_reply_and_fails_with_helper_alive() {
        let (_dir, server) = Fixture::script(HELPER_EXIT_BODY)
            .timeout(None)
            .spawn()
            .await;
        let ctx = nigiri_agent::tools::cli_tool_ctx();
        let output = run_tool_with(&server, "exit_with_helper", json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(output, "final reply");

        let error = tokio::time::timeout(
            WAIT,
            run_tool_with(&server, "exit_with_helper", json!({}), &ctx),
        )
        .await
        .expect("a call after the direct child exits must not hang")
        .unwrap_err();
        assert!(
            error.contains("exited") || error.contains("closed"),
            "{error}"
        );
        assert_eq!(server.pending_count(), 0);
        wait_tasks_stopped(&server).await;
        server.shutdown();
    }

    #[tokio::test]
    async fn dead_script_releases_io_tasks() {
        let (_dir, server) = Fixture::script(EXIT_BODY).spawn().await;
        let error = run_tool(&server, "die", json!({})).await.unwrap_err();
        assert!(
            error.contains("exited") || error.contains("closed"),
            "{error}"
        );
        wait_tasks_stopped(&server).await;
        server.shutdown();
    }

    #[tokio::test]
    async fn shutdown_kills_child_and_rejects_calls() {
        let mut fixture = Fixture::script(PID_BODY);
        let pid_file = fixture.path("pid");
        fixture.spec.env.push((
            "PID_FILE".to_owned(),
            pid_file.to_string_lossy().into_owned(),
        ));
        let (_dir, server) = fixture.spawn().await;
        let pid = read_pid(&pid_file);
        assert!(process_alive(pid), "child should be running");

        server.shutdown();
        server.shutdown();
        wait_reaped(pid).await;
        assert_eq!(server.pending_count(), 0);

        let error = expect_error(server.run(json!({})).await, "server is dead");
        assert!(matches!(error, ScriptError::Dead { .. }), "{error}");
        assert!(error.to_string().contains("shut down"), "{error}");
    }

    #[tokio::test]
    async fn dropping_server_kills_child() {
        let mut fixture = Fixture::script(PID_BODY);
        let pid_file = fixture.path("pid");
        fixture.spec.env.push((
            "PID_FILE".to_owned(),
            pid_file.to_string_lossy().into_owned(),
        ));
        let (_dir, server) = fixture.spawn().await;
        let pid = read_pid(&pid_file);
        assert!(process_alive(pid), "child should be running");
        drop(server);
        wait_reaped(pid).await;
    }

    #[tokio::test]
    async fn rejects_invalid_specs() {
        let long_name = "a".repeat(MAX_SCRIPT_NAME_LEN + 1);
        let cases: [(&str, ScriptSpec); 7] = [
            ("empty name", bare_spec("")),
            ("bad name", bare_spec("has space")),
            ("long name", bare_spec(&long_name)),
            (
                "empty command",
                ScriptSpec {
                    command: "   ".to_owned(),
                    ..bare_spec("valid")
                },
            ),
            (
                "bad env key",
                ScriptSpec {
                    env: vec![("1BAD".to_owned(), "v".to_owned())],
                    ..bare_spec("valid")
                },
            ),
            (
                "bad env char",
                ScriptSpec {
                    env: vec![("BAD-NAME".to_owned(), "v".to_owned())],
                    ..bare_spec("valid")
                },
            ),
            (
                "reserved env",
                ScriptSpec {
                    env: vec![("NIGIRI_SCRIPT_NAME".to_owned(), "v".to_owned())],
                    ..bare_spec("valid")
                },
            ),
        ];
        for (label, spec) in cases {
            let err = expect_error(ScriptServer::spawn(spec).await, label);
            assert!(
                matches!(
                    err,
                    ScriptError::InvalidSpec { .. } | ScriptError::InvalidEnv { .. }
                ),
                "{label}: {err}"
            );
        }
    }
}
