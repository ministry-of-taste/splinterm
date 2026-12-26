//! The worker can request only the operations listed here. Resolve parent
//! hints, validate the classic shape and keep exact-target checks in Rust.

use std::sync::Mutex;

use serde_json::{Value, json};

use super::{Op, Report, invalid, wait::Wait};
use crate::{
    control::run::RunControls,
    dispatch::{self, Client, CursorRegistry, DispatchFailure},
    tools,
};

pub(super) struct Api<'a> {
    pub(super) client: Client<'a>,
    pub(super) cursors: &'a Mutex<CursorRegistry>,
    pub(super) wait: Option<Wait>,
    pub(super) controls: RunControls,
    requested: bool,
}

pub(super) fn target(arguments: &mut Value) -> Result<u64, DispatchFailure> {
    let value = arguments
        .as_object_mut()
        .and_then(|map| map.remove("incarnation"));
    value
        .and_then(|number| number.as_u64())
        .filter(|&number| (1..=9_007_199_254_740_991).contains(&number))
        .ok_or_else(invalid)
}

pub(super) fn lair_hint(args: &mut Value) -> Result<(), DispatchFailure> {
    if args.get("lair_id").is_none() {
        args["lair_id"] = Value::String(std::env::var("SPLINTERM_LAIR_ID").map_err(|_| {
            DispatchFailure::new(
                "invalid_argument",
                "pass a Lair ID outside a Splinterm workspace",
                false,
            )
        })?);
    }
    Ok(())
}

pub(crate) fn validate(tool: &str, args: &Value) -> Result<(), DispatchFailure> {
    if tools::requires_confirmation(tool) && args["confirm"] != true {
        return Err(DispatchFailure::new(
            "confirmation_required",
            "pass {confirm:true} to confirm this destructive operation",
            false,
        ));
    }
    if args
        .get("incarnation")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 9_007_199_254_740_991)
    {
        return Err(invalid());
    }
    tools::validate_arguments(tool, args).map_err(|_| invalid())
}

pub(super) fn checked_output(
    report: &mut Report,
    tool: &str,
    value: Value,
) -> Result<Value, DispatchFailure> {
    tools::validate_output(tool, &value).map_err(|_| DispatchFailure::internal())?;
    report.untrusted |= value["content_trust"] == "untrusted_terminal_data";
    report.truncated |= value["truncated"] == true;
    Ok(value)
}

impl<'a> Api<'a> {
    pub(super) fn new(client: Client<'a>, cursors: &'a Mutex<CursorRegistry>) -> Self {
        Self {
            client,
            cursors,
            wait: None,
            controls: RunControls::default(),
            requested: false,
        }
    }

    fn mutation(&mut self, op: Op, args: &mut Value) -> Result<&'static str, DispatchFailure> {
        let tool = match op {
            Op::AuthorizationStatus
            | Op::Split
            | Op::Relaunch
            | Op::Restore
            | Op::Close
            | Op::Rename
            | Op::SetRatio
            | Op::SetDefaultFocus => {
                self.client.incarnation = Some(target(args)?);
                match op {
                    Op::AuthorizationStatus => "splinterm.authorization_status",
                    Op::Split => "splinterm.split_splint",
                    Op::Relaunch => "splinterm.relaunch_splint",
                    Op::Restore => "splinterm.restore_splint",
                    Op::Close => "splinterm.close_splint",
                    Op::Rename => "splinterm.rename_splint",
                    Op::SetRatio => "splinterm.set_split_ratio",
                    _ => "splinterm.set_dojo_default_focus",
                }
            }
            Op::RequestAccess => {
                if self.requested {
                    return Err(super::limit());
                }
                lair_hint(args)?;
                validate("splinterm.request_lair_access", args)?;
                self.requested = true;
                "splinterm.request_lair_access"
            }
            Op::Audit => "splinterm.inspect_audit",
            Op::Revoke => "splinterm.revoke_access",
            Op::CreateLair => "splinterm.create_lair",
            Op::NewDojo => "splinterm.new_dojo",
            Op::RestoreDojo => "splinterm.restore_dojo",
            Op::RestoreLair => "splinterm.restore_lair",
            Op::CloseDojo => "splinterm.close_dojo",
            Op::Kill => "splinterm.kill_splint",
            Op::RenameLair => "splinterm.rename_lair",
            Op::RenameDojo => "splinterm.rename_dojo",
            Op::Status => "splinterm.report_agent_status",
            _ => return Err(invalid()),
        };
        Ok(tool)
    }

    pub(super) async fn call(
        &mut self,
        report: &mut Report,
        op: Op,
        mut args: Value,
    ) -> Result<Value, DispatchFailure> {
        self.client.incarnation = None;
        let mut lair = None;
        let tool = match op {
            Op::Ping => "splinterm.ping",
            Op::ListLairs => "splinterm.list_lairs",
            Op::Lairs => "splinterm.inspect_topology",
            Op::Lair => {
                lair_hint(&mut args)?;
                let id = args
                    .as_object_mut()
                    .and_then(|map| map.remove("lair_id"))
                    .ok_or_else(invalid)?;
                if !id.as_str().is_some_and(tools::canonical_uuid) {
                    return Err(invalid());
                }
                lair = Some(id);
                "splinterm.inspect_topology"
            }
            Op::SelfPane => {
                if !args.as_object().is_some_and(serde_json::Map::is_empty) {
                    return Err(invalid());
                }
                let Some((id, incarnation)) = dispatch::self_target()? else {
                    return Ok(Value::Null);
                };
                self.client.incarnation = Some(incarnation);
                args = json!({"splint_id":id.to_string()});
                "splinterm.inspect_splint"
            }
            Op::Splint => {
                if args.get("incarnation").is_some() {
                    self.client.incarnation = Some(target(&mut args)?);
                }
                "splinterm.inspect_splint"
            }
            Op::Screen | Op::Scrollback | Op::Search => {
                self.client.incarnation = Some(target(&mut args)?);
                match op {
                    Op::Screen => "splinterm.read_terminal",
                    Op::Scrollback => "splinterm.read_scrollback",
                    _ => "splinterm.search_scrollback",
                }
            }
            Op::WaitFor => return self.start_wait(report, args).await,
            Op::WaitNext => return self.next_wait(report).await,
            Op::WaitEnd => return self.end_wait().await,
            Op::Acquire
            | Op::Transfer
            | Op::Input
            | Op::Resize
            | Op::Transfers
            | Op::Decide
            | Op::Release => {
                return self
                    .controls
                    .call(&mut self.client, op, args, report.calls.last_mut())
                    .await;
            }
            _ => self.mutation(op, &mut args)?,
        };
        validate(tool, &args)?;
        let output = dispatch::dispatch_on(tool, &args, &mut self.client, self.cursors).await?;
        let mut output = checked_output(report, tool, output)?;
        let resource = &output["resource"];
        match op {
            Op::Screen | Op::Scrollback | Op::Search => {
                dispatch::check_incarnation(
                    self.client.incarnation,
                    resource["incarnation"].as_u64(),
                )?;
            }
            Op::SelfPane => {
                dispatch::check_incarnation(
                    self.client.incarnation,
                    resource["current_incarnation"].as_u64(),
                )?;
            }
            _ => {}
        }
        if let Some(id) = lair {
            let list = output["data"]["lairs"]
                .as_array_mut()
                .ok_or_else(DispatchFailure::internal)?;
            list.retain(|item| item["lair_id"] == id);
            if list.len() != 1 {
                return Err(DispatchFailure::new(
                    "not_found",
                    "the Lair is unavailable",
                    false,
                ));
            }
        }
        Ok(output)
    }
}
