//! Bounded Code Mode execution. Only this parent owns the deadline, call
//! ledger, daemon credentials and trust decision.

pub(crate) mod api;
mod frame;
mod sandbox;
pub(crate) mod surface;
mod wait;
mod worker;

use std::{
    path::Path,
    process::{ExitCode, Stdio},
    sync::Mutex,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    time::{Instant, sleep, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::dispatch::{self, Client, CursorRegistry, DispatchFailure};
use api::Api;
pub(crate) use frame::Op;
use frame::{Fault, Frame};

pub const RUNNER: &str = "--splinterm-internal-code-runner-v1";
const MAX_CALLS: usize = 64;
const MAX_LOG_BYTES: usize = 16 * 1024;
const MAX_RESULT: usize = 256 * 1024;

#[must_use]
pub fn child() -> ExitCode {
    match worker::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

impl Op {
    fn can_change_state(self, args: &Value) -> bool {
        match self {
            Self::Acquire => args["takeover"] == true,
            Self::Sleep
            | Self::Log
            | Self::Ping
            | Self::SelfPane
            | Self::ListLairs
            | Self::Lair
            | Self::Lairs
            | Self::Splint
            | Self::Screen
            | Self::Scrollback
            | Self::Search
            | Self::JumpPrompt
            | Self::LastCommandOutput
            | Self::WaitFor
            | Self::WaitNext
            | Self::WaitEnd
            | Self::Transfers
            | Self::Release
            | Self::AuthorizationStatus
            | Self::Audit => false,
            // New operations get conservative replay guidance by default.
            _ => true,
        }
    }
}

#[derive(Default)]
struct Report {
    logs: Vec<String>,
    log_bytes: usize,
    calls: Vec<Value>,
    errors: Vec<(u32, DispatchFailure)>,
    untrusted: bool,
    truncated: bool,
    timed_out: bool,
    replay_warning: Option<&'static str>,
}

fn error_value(failure: &DispatchFailure, replay_warning: Option<&str>) -> Value {
    use crate::control;
    // Classic recovery text sometimes names tools that this host cannot see.
    let (message, next) = match failure.message.as_ref() {
        control::TRANSFER_DENIED => (
            "the owner denied the transfer",
            Some("Wait for their instructions before requesting control again."),
        ),
        control::TRANSFER_CANCELLED => ("the control transfer was cancelled", None),
        control::TRANSFER_TIMED_OUT => (
            "the owner did not answer the transfer request in time",
            None,
        ),
        control::TAKEOVER_NEEDS_GRANT => (
            "a transfer or takeover needs Look and type or Manage access",
            Some("Use sp.requestAccess(lair, 'look_and_type') if appropriate."),
        ),
        dispatch::ALREADY_CONTROLLED => (
            "another client controls this pane",
            Some("Ask the owner using sp.withControl(s, callback, {transfer:true})."),
        ),
        dispatch::NOBODY_CONTROLS => (
            "the pane has no controller",
            Some("Use sp.withControl(s, callback)."),
        ),
        dispatch::RECLAIMED_BY_WINDOW => (
            "a person resized this pane and the Window took control",
            Some("Wait for instructions from the person before requesting control again."),
        ),
        dispatch::STILL_RUNNING_RELAUNCH | dispatch::STILL_RUNNING_CLOSE => (
            "this pane is still running",
            Some("Check sp.splint(s) again after the process exits."),
        ),
        dispatch::DOJO_STILL_RUNNING => (
            "the Dojo still has running panes",
            Some("Check sp.lair() before closing it."),
        ),
        splinterm_protocol::NO_WORKSPACE_GRANT => (
            "no workspace grant covers this read",
            Some("Use sp.requestAccess(lair, 'look') if appropriate."),
        ),
        message if failure.code == "unauthorized" => (
            message,
            Some("Check scope and request access with sp.requestAccess() if appropriate."),
        ),
        message => (message, None),
    };
    let retryable = failure.retryable && failure.message != control::TRANSFER_DENIED;
    let mut value = json!({
        "code": failure.code, "message": message, "retryable": retryable && replay_warning.is_none()
    });
    if let Some(warning) = replay_warning.filter(|_| retryable || failure.code == "internal") {
        value["next"] = json!(warning);
    } else if let Some(next) = next {
        value["next"] = json!(next);
    }
    value
}

pub(crate) fn invalid() -> DispatchFailure {
    DispatchFailure::new("invalid_argument", "invalid Code Mode arguments", false)
}

fn limit() -> DispatchFailure {
    DispatchFailure::new(
        "resource_limit",
        "the run exceeded an operation or size limit",
        false,
    )
}

impl Report {
    fn finish(mut self, outcome: Result<Value, DispatchFailure>) -> Value {
        let mut result = Value::Null;
        let error = match outcome {
            Ok(value) => {
                if serde_json::to_vec(&value).is_ok_and(|bytes| bytes.len() <= MAX_RESULT) {
                    result = value;
                } else {
                    self.truncated = true;
                }
                None
            }
            Err(failure) => Some(error_value(&failure, self.replay_warning)),
        };
        let mut envelope = json!({
            "schema": "splinterm.mcp.v3", "ok": error.is_none(), "result": result,
            "calls": self.calls, "logs": self.logs, "truncated": self.truncated,
            "timed_out": self.timed_out,
            "content_trust": if self.untrusted { "untrusted_terminal_data" } else { "trusted_metadata" }
        });
        if let Some(error) = error {
            envelope["error"] = error;
        }
        envelope
    }

    fn log(&mut self, text: &str) {
        let mut end = text.len().min(MAX_LOG_BYTES - self.log_bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.truncated |= end != text.len();
        if end != 0 {
            self.log_bytes += end;
            self.logs.push(text[..end].to_owned());
        }
    }

    async fn operation(
        &mut self,
        api: &mut Api<'_>,
        op: Op,
        args: Value,
    ) -> Result<Value, DispatchFailure> {
        match op {
            Op::Log => self.log(args["text"].as_str().ok_or_else(invalid)?),
            Op::Sleep => {
                let ms = args["ms"]
                    .as_u64()
                    .filter(|ms| *ms <= 50_000)
                    .ok_or_else(invalid)?;
                sleep(Duration::from_millis(ms)).await;
            }
            _ => {
                // A rejected preflight is safe to retry. A lost acknowledgement
                // can leave an effect even when this call returned an error.
                let write = op.can_change_state(&args);
                let result = api.call(self, op, args).await;
                if write {
                    match &result {
                        Ok(_) => {
                            self.replay_warning.get_or_insert(
                                "An earlier action succeeded. Check the current state before repeating it.",
                            );
                        }
                        Err(error)
                            if matches!(error.code, "timeout" | "cancelled" | "internal") =>
                        {
                            self.replay_warning = Some(
                                "An action may have committed. Check the current state before repeating it.",
                            );
                        }
                        _ => {}
                    }
                }
                return result;
            }
        }
        Ok(Value::Null)
    }

    async fn exchange(
        &mut self,
        api: &mut Api<'_>,
        mut input: ChildStdin,
        mut output: ChildStdout,
        code: &str,
    ) -> Result<Value, DispatchFailure> {
        send(&mut input, code.as_bytes()).await?;
        let mut sequence = 0u32;
        loop {
            let size = output
                .read_u32()
                .await
                .map_err(|_| DispatchFailure::internal())? as usize;
            if size == 0 || size > frame::MAX_FRAME {
                return Err(limit());
            }
            let mut bytes = vec![0; size];
            output
                .read_exact(&mut bytes)
                .await
                .map_err(|_| DispatchFailure::internal())?;
            let (id, op, args) = match frame::decode(&bytes)
                .ok_or_else(DispatchFailure::internal)?
            {
                Frame::Done { result } => return Ok(result),
                Frame::Fault { fault } => {
                    return Err(match fault {
                        Fault::Syntax => DispatchFailure::new(
                            "invalid_argument",
                            "Use a JavaScript function body. TypeScript declarations are for reference only.",
                            false,
                        ),
                        Fault::Exception => DispatchFailure::new(
                            "invalid_argument",
                            "JavaScript failed or returned a non-JSON value",
                            false,
                        ),
                        Fault::Limit => {
                            self.truncated = true;
                            limit()
                        }
                    });
                }
                Frame::Uncaught { id } => {
                    return Err(self
                        .errors
                        .iter()
                        .find(|(request, _)| *request == id)
                        .map_or_else(DispatchFailure::internal, |(_, error)| error.clone()));
                }
                Frame::Call { id, op, args } => (id, op, args),
            };
            sequence = sequence.checked_add(1).ok_or_else(limit)?;
            let continuation = matches!(op, Op::WaitNext | Op::WaitEnd);
            if sequence != id
                || api.wait.is_some() != continuation
                || (matches!(op, Op::WaitNext)
                    && api.wait.as_ref().is_some_and(|wait| wait.finished))
            {
                return Err(invalid());
            }
            if !continuation {
                if self.calls.len() >= MAX_CALLS {
                    return Err(limit());
                }
                self.calls.push(json!({"op": op, "ok":false}));
            }
            let result = self.operation(api, op, args).await;
            let summary = self.calls.last_mut().ok_or_else(invalid)?;
            if !continuation || result.is_err() {
                summary["ok"] = json!(result.is_ok());
            }
            let reply = match result {
                Ok(value) => json!({"id":id,"value":value}),
                Err(failure) => {
                    if matches!(op, Op::WaitNext)
                        && let Some(wait) = api.wait.as_mut()
                    {
                        wait.finished = true;
                    }
                    let value = error_value(&failure, self.replay_warning);
                    self.errors.push((id, failure));
                    json!({"id":id,"error":value})
                }
            };
            let reply = serde_json::to_vec(&reply).map_err(|_| DispatchFailure::internal())?;
            send(&mut input, &reply).await?;
        }
    }
}

async fn send(input: &mut ChildStdin, bytes: &[u8]) -> Result<(), DispatchFailure> {
    if bytes.len() > crate::MAXIMUM_TOOL_RESPONSE_BYTES {
        return Err(limit());
    }
    let size = u32::try_from(bytes.len()).map_err(|_| limit())?;
    input
        .write_u32(size)
        .await
        .map_err(|_| DispatchFailure::internal())?;
    input
        .write_all(bytes)
        .await
        .map_err(|_| DispatchFailure::internal())
}

pub async fn execute(
    binary: &Path,
    code: &str,
    timeout_ms: u64,
    cancellation: &CancellationToken,
) -> Value {
    let cursors = Mutex::new(CursorRegistry::default());
    execute_on(binary, code, timeout_ms, cancellation, None, &cursors).await
}

pub(crate) async fn execute_on(
    binary: &Path,
    code: &str,
    timeout_ms: u64,
    cancellation: &CancellationToken,
    socket: Option<&Path>,
    cursors: &Mutex<CursorRegistry>,
) -> Value {
    let mut report = Report::default();
    if code.is_empty()
        || code.len() > crate::MAXIMUM_LINE_BYTES
        || !(1..=50_000).contains(&timeout_ms)
    {
        return report.finish(Err(invalid()));
    }
    let until = Instant::now() + Duration::from_millis(timeout_ms);
    let mut client = Client::new(cancellation, socket);
    client.until = Some(until);
    let mut api = Api::new(client, cursors);
    let mut command = Command::new(binary);
    splinterm_inherited_fd::isolate_worker_stdio(command.as_std_mut());
    let Ok(mut child) = command
        .arg(RUNNER)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return report.finish(Err(DispatchFailure::internal()));
    };
    let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill().await;
        return report.finish(Err(DispatchFailure::internal()));
    };
    let result = tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            Err(DispatchFailure::new("cancelled", "the run was cancelled", false))
        }
        result = timeout_at(until, report.exchange(&mut api, input, output, code)) => {
            result.unwrap_or_else(|_| {
                report.timed_out = true;
                Ok(Value::Null)
            })
        }
    };
    // A successful final frame is sufficient. Never wait for untrusted JS
    // teardown or any remaining jobs before closing the connection.
    let _ = child.start_kill();
    let _ = child.wait().await;
    report.finish(result)
}

/// Sends the given bridge operations through a single run against a private
/// daemon. Only the integration-test crate supplies the socket and operations.
#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub async fn operations_for_integration_test(socket: &Path, operations: &[(&str, Value)]) -> Value {
    let cancellation = CancellationToken::new();
    let mut client = Client::new(&cancellation, Some(socket));
    client.until = Some(Instant::now() + Duration::from_secs(10));
    let cursors = Mutex::default();
    let mut api = Api::new(client, &cursors);
    let mut report = Report::default();
    let mut results = Vec::new();
    for (op, args) in operations {
        let Ok(op) = serde_json::from_value::<Op>(json!(op)) else {
            return report.finish(Err(invalid()));
        };
        match report.operation(&mut api, op, args.clone()).await {
            Ok(value) => results.push(value),
            Err(error) => return report.finish(Err(error)),
        }
    }
    report.finish(Ok(Value::Array(results)))
}

#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub async fn execute_for_integration_test(binary: &Path, socket: &Path, code: &str) -> Value {
    let cursors = Mutex::default();
    execute_on(
        binary,
        code,
        5000,
        &CancellationToken::new(),
        Some(socket),
        &cursors,
    )
    .await
}

/// Drive a real run's bridge from the headless daemon integration tests.
#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub struct TestRun<'a>(Api<'a>);

#[cfg(feature = "integration-test")]
impl TestRun<'_> {
    pub async fn call(&mut self, op: &str, args: Value) -> Result<Value, &'static str> {
        let op = serde_json::from_value(json!(op)).map_err(|_| "invalid_argument")?;
        let mut report = Report::default();
        report
            .operation(&mut self.0, op, args)
            .await
            .map_err(|e| e.code)
    }
}

#[cfg(feature = "integration-test")]
#[doc(hidden)]
pub async fn test_run(socket: &Path, test: impl AsyncFnOnce(&mut TestRun<'_>)) {
    let cancel = CancellationToken::new();
    let cursors = Mutex::default();
    let mut client = Client::new(&cancel, Some(socket));
    client.until = Some(Instant::now() + Duration::from_secs(15));
    test(&mut TestRun(Api::new(client, &cursors))).await;
}
