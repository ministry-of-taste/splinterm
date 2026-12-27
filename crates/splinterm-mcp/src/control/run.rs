//! A run owns one connection. Unlike classic, it has no controller actors
//! or cross-request handles. A nested callback gets its own bounded view
//! of the lease. Closing the socket drops every lease on abrupt termination.

use std::collections::HashMap;

use serde_json::{Value, json};
use splinterm_core::SplintId;
use splinterm_protocol::{
    ControlLossReason, ControlMode, ControlTransferDecision, ControlTransferOutcome, Request,
    Response, ServerFrame, SubscriptionEvent,
};
use tokio::time::{Instant, timeout_at};

use super::{
    MAXIMUM_CONTROL_HANDLES, Metadata, TRANSFER_LIFETIME, Tokens, action_request, check_input_size,
    ended_transfer_failure, invalid_handle, needs_takeover_grant, parse_incarnation, parse_modes,
    parse_splint, reclaimed_handle, stale_handle, transfer_timed_out, unanswered_transfer,
};
use crate::{
    code::{Op, api::validate, invalid},
    dispatch::{Client, DispatchFailure},
    tools,
};

type Result<T> = std::result::Result<T, DispatchFailure>;

#[derive(Default)]
pub(crate) struct RunControls {
    leases: Vec<Lease>,
    tokens: Tokens,
}

struct Lease {
    scopes: HashMap<String, Vec<ControlMode>>,
    id: u64,
    target: Metadata,
    stream: Option<Stream>,
    offer: Option<(u64, String)>,
    ownership: Ownership,
}

#[derive(Clone, Copy)]
enum Ownership {
    // The subscription starts before acquisition, so older owners' status
    // changes may already be queued when the grant arrives.
    AwaitingLocalStatus,
    Local,
    Ended,
    Reclaimed,
}

impl Ownership {
    fn check(self) -> Result<()> {
        match self {
            Self::AwaitingLocalStatus | Self::Local => Ok(()),
            Self::Ended => Err(stale_handle()),
            Self::Reclaimed => Err(reclaimed_handle()),
        }
    }
}

struct Stream {
    id: u64,
    sequence: u64,
}

impl Stream {
    fn advance(&mut self, next: u64) -> Result<()> {
        if self.sequence.checked_add(1) != Some(next) {
            return Err(DispatchFailure::internal());
        }
        self.sequence = next;
        Ok(())
    }
}

impl RunControls {
    pub(crate) async fn call(
        &mut self,
        client: &mut Client<'_>,
        op: Op,
        mut args: Value,
        summary: Option<&mut Value>,
    ) -> Result<Value> {
        let tool = match op {
            Op::Acquire => "splinterm.acquire_control",
            Op::Transfer => "splinterm.request_control_transfer",
            Op::Decide => "splinterm.decide_control_transfer",
            Op::Release | Op::Transfers => "splinterm.release_control",
            Op::Input => "splinterm.input",
            Op::Resize => "splinterm.resize",
            _ => return Err(invalid()),
        };
        if matches!(op, Op::Acquire | Op::Transfer) {
            validate(tool, &args)?;
            return self
                .acquire(client, &args, matches!(op, Op::Transfer))
                .await;
        }
        let handle = args["controller_handle"]
            .as_str()
            .ok_or_else(invalid_handle)?
            .to_owned();
        if matches!(op, Op::Decide) {
            args.as_object_mut()
                .ok_or_else(invalid)?
                .remove("controller_handle");
        }
        validate(tool, &args)?;
        let index = self
            .leases
            .iter()
            .position(|lease| lease.scopes.contains_key(&handle))
            .ok_or_else(stale_handle)?;
        if matches!(op, Op::Release) {
            self.release(client, index, &handle).await?;
            return Ok(Value::Null);
        }
        if matches!(op, Op::Transfers) {
            // Establish a response boundary and consume events already read
            // while awaiting this and earlier replies, without polling for input.
            if !matches!(client.request(Request::Ping).await?, Response::Pong) {
                return Err(DispatchFailure::internal());
            }
            let connection = &mut client.session().await?.connection;
            while let Some(frame) = connection.take_queued_event() {
                let ServerFrame::Event {
                    subscription_id,
                    sequence,
                    event,
                } = frame
                else {
                    return Err(DispatchFailure::internal());
                };
                self.event(subscription_id, sequence, &event)?;
            }
        }
        let lease = &mut self.leases[index];
        lease.ownership.check()?;
        match op {
            Op::Transfers if lease.stream.is_none() => {
                return Err(DispatchFailure::new(
                    "unauthorized",
                    "control transfer notifications need permission to observe the pane",
                    false,
                ));
            }
            Op::Transfers => {
                return Ok(lease
                    .offer
                    .as_ref()
                    .map_or_else(|| json!([]), |(_, token)| json!([{"id":token}])));
            }
            Op::Decide => lease.decide(client, &args).await?,
            Op::Input | Op::Resize => {
                let bytes = lease.action(client, &handle, op, &args).await?;
                if let (Some(summary), Some(size)) = (summary, bytes) {
                    summary["bytes"] = json!(size);
                }
            }
            _ => return Err(invalid()),
        }
        Ok(Value::Null)
    }

    async fn acquire(
        &mut self,
        client: &mut Client<'_>,
        args: &Value,
        transfer: bool,
    ) -> Result<Value> {
        let splint_id = parse_splint(args)?;
        let incarnation = parse_incarnation(args)?;
        let modes = parse_modes(args).map_err(|_| invalid())?;
        let handle = self.tokens.token("ctl")?;
        if let Some(lease) = self.leases.iter_mut().find(|lease| {
            lease.target.splint_id == splint_id && lease.target.incarnation == incarnation
        }) {
            lease.ownership.check()?;
            if modes.iter().any(|m| !lease.target.modes.contains(m)) {
                return Err(invalid_handle());
            }
            lease.scopes.insert(handle.clone(), modes);
            return Ok(json!(handle));
        }
        if self.leases.len() >= MAXIMUM_CONTROL_HANDLES {
            return Err(DispatchFailure::resource_limit());
        }

        // Subscribe first so a request immediately after acquisition cannot
        // fall in the gap. A narrow grant can still send input without observing.
        let mut stream = match client
            .request(Request::SubscribeControl {
                splint_id,
                incarnation,
            })
            .await
        {
            Ok(Response::ControlSubscribed {
                subscription_id,
                status,
            }) if subscription_id != 0
                && status.splint_id == splint_id
                && status.incarnation == incarnation
                && status.validate().is_ok() =>
            {
                Some(Stream {
                    id: subscription_id,
                    sequence: 0,
                })
            }
            Err(error) if !transfer && error.code == "unauthorized" => None,
            Err(error) if transfer => return Err(needs_takeover_grant(error)),
            Err(error) => return Err(error),
            _ => return Err(DispatchFailure::internal()),
        };
        let target = Target {
            splint_id,
            incarnation,
            modes,
        };
        let grant = if let Some(events) = stream.as_mut().filter(|_| transfer) {
            self.transfer(client, &target, events).await
        } else {
            target.acquire(client, args["takeover"] == true).await
        };
        let (id, lair_id, dojo_id) = match grant {
            Ok(grant) => grant,
            Err(error) => {
                // The daemon may already have closed this connection on
                // transfer timeout. Preserve the reason the acquisition failed.
                let _ = detach(client, stream).await;
                return Err(error);
            }
        };
        let modes = target.modes;
        self.leases.push(Lease {
            scopes: HashMap::from([(handle.clone(), modes.clone())]),
            id,
            target: Metadata {
                lair_id,
                dojo_id,
                splint_id,
                incarnation,
                modes,
            },
            stream,
            offer: None,
            ownership: Ownership::AwaitingLocalStatus,
        });
        Ok(json!(handle))
    }

    async fn release(&mut self, client: &mut Client<'_>, index: usize, handle: &str) -> Result<()> {
        let lease = &mut self.leases[index];
        lease.scopes.remove(handle);
        if !lease.scopes.is_empty() {
            return Ok(());
        }
        let lease = self.leases.swap_remove(index);
        let released = if matches!(lease.ownership, Ownership::Ended | Ownership::Reclaimed) {
            Ok(())
        } else {
            acknowledge(
                client,
                Request::ReleaseControl {
                    controller_id: lease.id,
                },
            )
            .await
        };
        released.and(detach(client, lease.stream).await)
    }

    pub(crate) fn event(
        &mut self,
        id: u64,
        sequence: u64,
        event: &SubscriptionEvent,
    ) -> Result<()> {
        let Some(lease) = self
            .leases
            .iter_mut()
            .find(|l| l.stream.as_ref().is_some_and(|s| s.id == id))
        else {
            // A final event from a detached subscription may be in the queue.
            return Ok(());
        };
        lease
            .stream
            .as_mut()
            .ok_or_else(DispatchFailure::internal)?
            .advance(sequence)?;
        match *event {
            SubscriptionEvent::ControlTransferRequested { transfer_id } if transfer_id != 0 => {
                lease.offer = Some((transfer_id, self.tokens.token("xfer")?));
            }
            SubscriptionEvent::ControlTransferResolved { transfer_id, .. } => {
                if lease
                    .offer
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending == transfer_id)
                {
                    lease.offer = None;
                }
            }
            SubscriptionEvent::ControlStatusChanged { status } => {
                if status.validate().is_err()
                    || status.splint_id != lease.target.splint_id
                    || status.incarnation != lease.target.incarnation
                {
                    return Err(DispatchFailure::internal());
                }
                if status.lost_reason == Some(ControlLossReason::ReclaimedByWindow) {
                    lease.ownership = Ownership::Reclaimed;
                    lease.offer = None;
                } else if status.locally_owned {
                    if matches!(lease.ownership, Ownership::AwaitingLocalStatus) {
                        lease.ownership = Ownership::Local;
                    }
                } else if matches!(lease.ownership, Ownership::Local) {
                    lease.ownership = Ownership::Ended;
                    lease.offer = None;
                }
            }
            SubscriptionEvent::AccessRevoked { .. } => {
                lease.offer = None;
                return Err(DispatchFailure::new(
                    "unauthorized",
                    "control subscription revoked",
                    false,
                ));
            }
            SubscriptionEvent::HandoffStatus { .. } => {}
            _ => return Err(DispatchFailure::internal()),
        }
        Ok(())
    }

    async fn transfer(
        &mut self,
        client: &mut Client<'_>,
        target: &Target,
        stream: &mut Stream,
    ) -> Result<Grant> {
        let start = Instant::now();
        let Response::ControlTransferPending {
            transfer_id,
            lair_id,
            dojo_id,
        } = client
            .request(Request::RequestControlTransfer {
                splint_id: target.splint_id,
                incarnation: target.incarnation,
                modes: target.modes.clone(),
            })
            .await
            .map_err(needs_takeover_grant)?
        else {
            return Err(DispatchFailure::internal());
        };
        if transfer_id == 0 {
            return Err(DispatchFailure::internal());
        }
        let connection = &mut client.session().await?.connection;
        loop {
            let frame = timeout_at(start + TRANSFER_LIFETIME, connection.next_server_frame())
                .await
                .map_err(|_| transfer_timed_out())?
                .map_err(|error| ended_transfer_failure(&error, start.elapsed()))?;
            let ServerFrame::Event {
                subscription_id,
                sequence,
                event,
            } = frame
            else {
                return Err(DispatchFailure::internal());
            };
            if subscription_id != stream.id {
                self.event(subscription_id, sequence, &event)?;
                continue;
            }
            stream.advance(sequence)?;
            match event {
                SubscriptionEvent::ControlTransferResolved {
                    transfer_id: resolved,
                    outcome,
                    controller_id,
                } if resolved == transfer_id => {
                    return match (outcome, controller_id) {
                        (ControlTransferOutcome::Granted, Some(id)) if id != 0 => {
                            Ok((id, lair_id, dojo_id))
                        }
                        _ => Err(unanswered_transfer(outcome)),
                    };
                }
                SubscriptionEvent::AccessRevoked { .. } => {
                    return Err(DispatchFailure::new(
                        "unauthorized",
                        "control transfer access was revoked",
                        false,
                    ));
                }
                SubscriptionEvent::HandoffStatus { .. }
                | SubscriptionEvent::ControlStatusChanged { .. } => {}
                _ => return Err(DispatchFailure::internal()),
            }
        }
    }
}

type Grant = (u64, splinterm_core::LairId, splinterm_core::DojoId);

struct Target {
    splint_id: SplintId,
    incarnation: u64,
    modes: Vec<ControlMode>,
}

impl Target {
    async fn acquire(&self, client: &mut Client<'_>, takeover: bool) -> Result<Grant> {
        let request = if takeover {
            Request::ForceControlTransfer {
                splint_id: self.splint_id,
                incarnation: self.incarnation,
            }
        } else {
            Request::AcquireControl {
                splint_id: self.splint_id,
                incarnation: self.incarnation,
                modes: self.modes.clone(),
            }
        };
        match client.request(request).await {
            Ok(Response::ControlGranted {
                controller_id,
                lair_id,
                dojo_id,
            }) if controller_id != 0 => Ok((controller_id, lair_id, dojo_id)),
            Err(error) if takeover => Err(needs_takeover_grant(error)),
            Err(error) => Err(error),
            _ => Err(DispatchFailure::internal()),
        }
    }
}

async fn acknowledge(client: &mut Client<'_>, request: Request) -> Result<()> {
    match client.request(request).await? {
        Response::Acknowledged => Ok(()),
        _ => Err(DispatchFailure::internal()),
    }
}

async fn detach(client: &mut Client<'_>, stream: Option<Stream>) -> Result<()> {
    if let Some(stream) = stream {
        acknowledge(
            client,
            Request::Detach {
                subscription_id: stream.id,
            },
        )
        .await?;
    }
    Ok(())
}

impl Lease {
    async fn decide(&mut self, client: &mut Client<'_>, args: &Value) -> Result<()> {
        let (transfer_id, _) = self
            .offer
            .as_ref()
            .filter(|(_, handle)| args["transfer_handle"] == *handle)
            .ok_or_else(stale_handle)?;
        let (decision, expected) = if args["decision"] == "accept" {
            (
                ControlTransferDecision::Accept,
                ControlTransferOutcome::Granted,
            )
        } else {
            (
                ControlTransferDecision::Deny,
                ControlTransferOutcome::Denied,
            )
        };
        let request = Request::DecideControlTransfer {
            transfer_id: *transfer_id,
            decision,
        };
        self.offer = None;
        match client.request(request).await? {
            Response::ControlTransferDecided {
                outcome,
                controller_id,
            } if outcome == expected
                && matches!(
                    (outcome, controller_id),
                    (ControlTransferOutcome::Granted, Some(1..))
                        | (ControlTransferOutcome::Denied, None)
                ) =>
            {
                if outcome == ControlTransferOutcome::Granted {
                    self.ownership = Ownership::Ended;
                }
                Ok(())
            }
            _ => Err(DispatchFailure::internal()),
        }
    }

    async fn action(
        &self,
        client: &mut Client<'_>,
        handle: &str,
        op: Op,
        args: &Value,
    ) -> Result<Option<usize>> {
        let mode = if matches!(op, Op::Input) {
            ControlMode::Input
        } else {
            ControlMode::Resize
        };
        if self.target.splint_id != parse_splint(args)?
            || self.target.incarnation != parse_incarnation(args)?
            || !self.scopes[handle].contains(&mode)
        {
            return Err(invalid_handle());
        }
        let (input, resize) = if mode == ControlMode::Input {
            (Some(tools::input_bytes(args).ok_or_else(invalid)?), None)
        } else {
            let dimension = |name: &str| {
                u16::try_from(args[name].as_u64().ok_or_else(invalid)?).map_err(|_| invalid())
            };
            (None, Some((dimension("columns")?, dimension("rows")?)))
        };
        let session = client.session().await?;
        let size = input.as_ref().map(Vec::len);
        check_input_size(size, session.connection.limits().maximum_input_bytes)?;
        let request = action_request(self.id, &self.target, input, resize)?;
        match session.request(request).await? {
            Response::TerminalActionAcknowledged {
                lair_id,
                dojo_id,
                splint_id,
                incarnation,
                ..
            } if lair_id == self.target.lair_id
                && dojo_id == self.target.dojo_id
                && splint_id == self.target.splint_id
                && incarnation == self.target.incarnation =>
            {
                Ok(size)
            }
            _ => Err(DispatchFailure::internal()),
        }
    }
}
