//! Bounded Code Mode execution. Only this parent owns the deadline, call
//! ledger, daemon credentials and trust decision.

mod frame;
mod sandbox;
mod worker;

use std::{
    path::Path,
    process::{ExitCode, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::dispatch::DispatchFailure;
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

#[derive(Default)]
struct Report {
    logs: Vec<String>,
    log_bytes: usize,
    calls: Vec<Value>,
    errors: Vec<(u32, DispatchFailure)>,
    untrusted: bool,
    truncated: bool,
    timed_out: bool,
}

fn error_value(failure: &DispatchFailure) -> Value {
    let mut value = json!({
        "code": failure.code, "message": failure.message, "retryable": failure.retryable
    });
    if failure.code == "unauthorized" {
        value["next"] =
            json!("Check scope and request access with sp.requestAccess() if appropriate.");
    }
    value
}

fn invalid() -> DispatchFailure {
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
            Err(failure) => Some(error_value(&failure)),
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

    async fn operation(&mut self, op: &str, args: &Value) -> Result<Value, DispatchFailure> {
        match op {
            "log" => self.log(args["text"].as_str().ok_or_else(invalid)?),
            "sleep" => {
                let ms = args["ms"]
                    .as_u64()
                    .filter(|ms| *ms <= 50_000)
                    .ok_or_else(invalid)?;
                sleep(Duration::from_millis(ms)).await;
            }
            _ => return Err(invalid()),
        }
        Ok(Value::Null)
    }

    async fn exchange(
        &mut self,
        mut input: ChildStdin,
        mut output: ChildStdout,
        code: &str,
    ) -> Result<Value, DispatchFailure> {
        send(&mut input, code.as_bytes()).await?;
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
            if self.calls.len() >= MAX_CALLS {
                return Err(limit());
            }
            if id as usize != self.calls.len() + 1 || !matches!(op.as_str(), "log" | "sleep") {
                return Err(invalid());
            }
            let result = self.operation(&op, &args).await;
            self.calls.push(json!({"op": op, "ok": result.is_ok()}));
            let reply = match result {
                Ok(value) => json!({"id":id,"value":value}),
                Err(failure) => {
                    let value = error_value(&failure);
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
    let mut report = Report::default();
    if code.is_empty()
        || code.len() > crate::MAXIMUM_LINE_BYTES
        || !(1..=50_000).contains(&timeout_ms)
    {
        return report.finish(Err(invalid()));
    }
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
        result = timeout(Duration::from_millis(timeout_ms), report.exchange(input, output, code)) => {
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
