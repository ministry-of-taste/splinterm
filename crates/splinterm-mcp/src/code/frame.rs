//! Decoded independently of the engine. The parent never trusts child
//! identifiers, operation names, status, diagnostics or trust labels.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_FRAME: usize = 256 * 1024 + 1024;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Op {
    Sleep,
    Log,
    Ping,
    #[serde(rename = "self")]
    SelfPane,
    ListLairs,
    Lair,
    Lairs,
    Splint,
    Screen,
    Scrollback,
    Search,
    JumpPrompt,
    LastCommandOutput,
    WaitFor,
    WaitNext,
    WaitEnd,
    Acquire,
    Transfer,
    Decide,
    Release,
    Input,
    Resize,
    Transfers,
    RequestAccess,
    AuthorizationStatus,
    Audit,
    Kill,
    Revoke,
    Close,
    CloseDojo,
    CloseFloatingSplint,
    Status,
    Relaunch,
    Restore,
    RestoreLair,
    RestoreDojo,
    CreateLair,
    NewDojo,
    Split,
    Rename,
    RenameDojo,
    RenameLair,
    SetRatio,
    SetDefaultFocus,
    SwapSplints,
    RotateDojo,
    TransposeSplit,
    EqualizeDojo,
    BreakSplintToDojo,
    JoinSplintIntoDojo,
    AddFloatingSplint,
    ToggleFloatingSplint,
    SetFloatingSplintRect,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Call { id: u32, op: Op, args: Value },
    Done { result: Value },
    Uncaught { id: u32 },
    Fault { fault: Fault },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fault {
    Syntax,
    Exception,
    Limit,
}

pub fn decode(bytes: &[u8]) -> Option<Frame> {
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return None;
    }
    let frame = serde_json::from_slice(bytes).ok()?;
    if let Frame::Call { id, op, args } = &frame {
        let fields = args.as_object()?;
        if *id == 0
            || match op {
                Op::Log => fields.len() != 1 || !fields.contains_key("text"),
                Op::Sleep => fields.len() != 1 || !fields.contains_key("ms"),
                Op::WaitNext | Op::WaitEnd => !fields.is_empty(),
                _ => false,
            }
        {
            return None;
        }
    }
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_closed_frame_shapes_decode() {
        for message in [
            r#"{"kind":"done","result":1,"content_trust":"trusted_metadata"}"#,
            r#"{"kind":"call","id":1,"op":"unknown","args":{}}"#,
            r#"{"kind":"call","id":0,"op":"log","args":{"text":"test"}}"#,
            r#"{"kind":"call","id":1,"op":"log","args":{}}"#,
            r#"{"kind":"call","id":1,"op":"log","args":{"other":"test"}}"#,
            r#"{"kind":"call","id":1,"op":"sleep","args":{"other":0}}"#,
            r#"{"kind":"call","id":1,"op":"log","args":[]}"#,
            r#"{"kind":"call","id":1,"op":"sleep","args":{"ms":0,"other":true}}"#,
            r#"{"kind":"call","id":2,"op":"waitEnd","args":{"subscription_id":3}}"#,
            r#"{"kind":"call","id":1,"op":"log","op":"input","args":{}}"#,
            r#"{"kind":"fault","fault":"arbitrary message"}"#,
            r#"{"kind":"done","result":true}{}"#,
        ] {
            assert!(decode(message.as_bytes()).is_none());
        }
        assert!(decode(&vec![b' '; MAX_FRAME + 1]).is_none());
        assert!(matches!(
            decode(br#"{"kind":"call","id":1,"op":"log","args":{"text":"test"}}"#),
            Some(Frame::Call { id: 1, .. })
        ));
    }
}
