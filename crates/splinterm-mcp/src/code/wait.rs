//! One live subscription per wait. Reuse the resource update validator and
//! the screen projection. JavaScript matches text inside the isolated worker.

use std::time::Duration;

use serde_json::{Value, json};
use splinterm_core::SplintId;
use splinterm_protocol::{Request, Response, ServerFrame, SubscriptionEvent};
use tokio::time::{Instant, timeout_at};

use crate::{
    dispatch::{self, DispatchFailure},
    resources::{ResourceUri, Retained, update_retained},
    terminal_text::TerminalFormat,
};

use super::{
    Report,
    api::{Api, checked_output, target, validate},
    invalid,
};

const TOOL: &str = "splinterm.read_terminal";

pub(super) struct Wait {
    subscription: u64,
    sequence: u64,
    splint: SplintId,
    retained: Retained,
    until: Instant,
    idle: Option<Duration>,
    changed: Instant,
    pub(super) finished: bool,
}

fn millis(value: Option<Value>) -> Result<Option<Duration>, DispatchFailure> {
    value
        .map(|number| {
            number
                .as_u64()
                .filter(|&ms| (1..=50_000).contains(&ms))
                .map(Duration::from_millis)
                .ok_or_else(invalid)
        })
        .transpose()
}

impl Wait {
    fn sample(
        &mut self,
        report: &mut Report,
        finished: bool,
        timed_out: bool,
    ) -> Result<Value, DispatchFailure> {
        let Retained::Terminal {
            provenance,
            snapshot,
        } = &self.retained
        else {
            return Err(DispatchFailure::internal());
        };
        let output = dispatch::terminal_snapshot_output(
            TOOL,
            TerminalFormat::Text,
            self.splint,
            provenance,
            snapshot,
        )?;
        let output = checked_output(report, TOOL, output)?;
        self.finished = finished;
        Ok(json!({"text":output["data"]["text"],"timedOut":timed_out,"finished":finished}))
    }
}

impl Api<'_> {
    pub(super) async fn start_wait(
        &mut self,
        report: &mut Report,
        mut args: Value,
    ) -> Result<Value, DispatchFailure> {
        let incarnation = target(&mut args)?;
        let fields = args.as_object_mut().ok_or_else(invalid)?;
        let idle = millis(fields.remove("idle_ms"))?;
        let limit = millis(fields.remove("timeout_ms"))?;
        let matching = fields
            .remove("matching")
            .as_ref()
            .and_then(Value::as_bool)
            .ok_or_else(invalid)?;
        if idle.is_none() && !matching {
            return Err(invalid());
        }
        validate(TOOL, &args)?;
        let splint = dispatch::parse_splint(&args)?;
        let now = Instant::now();
        // Reserve time for detach and the final JS continuation.
        let budget = self
            .client
            .until
            .ok_or_else(DispatchFailure::internal)?
            .saturating_duration_since(now)
            .saturating_sub(Duration::from_millis(25));
        let until = now + limit.unwrap_or(budget).min(budget);
        let Response::Attached {
            subscription_id,
            provenance,
            snapshot,
        } = self
            .client
            .request(Request::Attach {
                splint_id: splint,
                incarnation: Some(incarnation),
                scrollback_rows: 0,
            })
            .await?
        else {
            return Err(DispatchFailure::internal());
        };
        if subscription_id == 0 {
            return Err(DispatchFailure::internal());
        }
        let received = provenance.incarnation;
        let mut wait = Wait {
            subscription: subscription_id,
            sequence: 0,
            splint,
            retained: Retained::Terminal {
                provenance,
                snapshot: Box::new(snapshot),
            },
            until,
            idle,
            changed: Instant::now(),
            finished: false,
        };
        let initial = dispatch::check_incarnation(Some(incarnation), Some(received))
            .and_then(|()| wait.sample(report, false, false));
        self.wait = Some(wait);
        if initial.is_err() {
            self.end_wait().await?;
        }
        initial
    }

    pub(super) async fn next_wait(
        &mut self,
        report: &mut Report,
    ) -> Result<Value, DispatchFailure> {
        let wait = self
            .wait
            .as_mut()
            .filter(|wait| !wait.finished)
            .ok_or_else(invalid)?;
        let deadline = wait
            .idle
            .map_or(wait.until, |idle| (wait.changed + idle).min(wait.until));
        let session = self.client.session().await?;
        loop {
            if Instant::now() >= deadline {
                return wait.sample(report, true, deadline == wait.until);
            }
            let Ok(frame) = timeout_at(deadline, session.connection.next_server_frame()).await
            else {
                return wait.sample(report, true, deadline == wait.until);
            };
            let ServerFrame::Event {
                subscription_id,
                sequence,
                event,
            } = frame.map_err(|error| dispatch::map_client_error(&error))?
            else {
                return Err(DispatchFailure::internal());
            };
            // A request may already have buffered events for an earlier
            // terminal subscription that has since been detached.
            if subscription_id != wait.subscription {
                continue;
            }
            wait.sequence += 1;
            if wait.sequence != sequence {
                return Err(DispatchFailure::internal());
            }
            match event {
                SubscriptionEvent::HandoffStatus { .. } => continue,
                SubscriptionEvent::AccessRevoked { .. } => {
                    return Err(DispatchFailure::new(
                        "unauthorized",
                        "terminal access was revoked",
                        false,
                    ));
                }
                _ => {}
            }
            update_retained(
                &mut wait.retained,
                ResourceUri::Terminal(wait.splint),
                event,
            )
            .map_err(|()| DispatchFailure::internal())?;
            wait.changed = Instant::now();
            return wait.sample(report, false, false);
        }
    }

    pub(super) async fn end_wait(&mut self) -> Result<Value, DispatchFailure> {
        let wait = self.wait.take().ok_or_else(invalid)?;
        match self
            .client
            .request(Request::Detach {
                subscription_id: wait.subscription,
            })
            .await?
        {
            Response::Acknowledged => Ok(Value::Null),
            _ => Err(DispatchFailure::internal()),
        }
    }
}
