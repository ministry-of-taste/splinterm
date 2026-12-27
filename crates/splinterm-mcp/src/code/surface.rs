//! The v3 catalog and its response boundary. Keep discovery independent of
//! the daemon and of the larger classic catalog.

use std::{
    path::Path,
    sync::{Arc, LazyLock, Mutex},
};

use rmcp::model::{CallToolResult, TaskSupport, Tool, ToolAnnotations, ToolExecution};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    MAXIMUM_TOOL_RESPONSE_BYTES,
    dispatch::{CursorRegistry, DispatchFailure},
    tools,
};

use super::{Report, execute_on, invalid};

pub(crate) const MAX_RUNS: usize = 2;
const RUN: &str = "splinterm.run";
const DOCS: &str = "splinterm.docs";
const HELP: &str = include_str!("../../../../docs/mcp-code.md");
static RESULT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../dist/schemas/mcp/v3/result.schema.json"
    ))
    .expect("frozen v3 result schema")
});

struct Definition {
    tool: Tool,
    schema: Value,
}

fn definition(name: &'static str, description: &'static str, raw: &str) -> Definition {
    let mut schema: Value = serde_json::from_str(raw).expect("frozen v3 input schema");
    let parameters = schema.as_object_mut().expect("v3 parameters");
    parameters.remove("$schema");
    parameters.remove("$id");
    let read_only = name == DOCS;
    let tool = Tool::new(name, description, Arc::new(parameters.clone()))
        .with_annotations(ToolAnnotations::from_raw(
            None,
            Some(read_only),
            Some(!read_only),
            Some(read_only),
            Some(false),
        ))
        .with_execution(ToolExecution::new().with_task_support(TaskSupport::Forbidden));
    Definition { tool, schema }
}

static CATALOG: LazyLock<[Definition; 2]> = LazyLock::new(|| {
    [
        definition(
            RUN,
            include_str!("../../../../tools/mcp/sp.d.ts"),
            include_str!("../../../../dist/schemas/mcp/v3/tools/run.input.schema.json"),
        ),
        definition(
            DOCS,
            "Read a Splinterm Code Mode topic with examples, limits and recovery steps. No daemon access.",
            include_str!("../../../../dist/schemas/mcp/v3/tools/docs.input.schema.json"),
        ),
    ]
});

pub(crate) fn catalog() -> Vec<Tool> {
    CATALOG.iter().map(|entry| entry.tool.clone()).collect()
}

pub(crate) fn find(name: &str) -> Option<Tool> {
    CATALOG
        .iter()
        .find(|def| def.tool.name == name)
        .map(|def| def.tool.clone())
}

fn help(topic: &str) -> Option<Value> {
    HELP.split("\n## ").skip(1).find_map(|section| {
        let (title, text) = section.split_once('\n')?;
        title
            .eq_ignore_ascii_case(topic)
            .then(|| Value::String(text.trim().to_owned()))
    })
}

fn failure(error: DispatchFailure) -> CallToolResult {
    CallToolResult::structured_error(Report::default().finish(Err(error)))
}

fn response(value: Value) -> CallToolResult {
    if tools::validate_schema(&RESULT, &value, &Value::Null, 0).is_err() {
        return failure(DispatchFailure::internal());
    }
    let result = if value["ok"] == true {
        CallToolResult::structured(value)
    } else {
        CallToolResult::structured_error(value)
    };
    if serde_json::to_vec(&result).map_or(true, |bytes| bytes.len() > MAXIMUM_TOOL_RESPONSE_BYTES) {
        return failure(DispatchFailure::resource_limit());
    }
    result
}

pub(crate) async fn call(
    name: &str,
    args: &Value,
    runs: &Semaphore,
    cancellation: &CancellationToken,
    cursors: &Mutex<CursorRegistry>,
) -> CallToolResult {
    let Some(entry) = CATALOG.iter().find(|def| def.tool.name == name) else {
        return failure(invalid());
    };
    if tools::validate_schema(&entry.schema, args, &Value::Null, 0).is_err() {
        return failure(invalid());
    }
    if name == DOCS {
        let text = args["topic"].as_str().and_then(help).ok_or_else(invalid);
        return response(Report::default().finish(text));
    }
    // Refuse excess runs immediately. Keep two active slots for resources,
    // discovery and documentation, even while both children are busy.
    let Ok(_slot) = runs.try_acquire() else {
        return failure(DispatchFailure::new(
            "resource_limit",
            "two Code Mode runs are already active",
            true,
        ));
    };
    let value = execute_on(
        Path::new("/proc/self/exe"),
        args["code"].as_str().unwrap_or_default(),
        args["timeout_ms"].as_u64().unwrap_or(15_000),
        cancellation,
        None,
        cursors,
    )
    .await;
    response(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_topic_has_help() {
        let topics = CATALOG[1].schema["properties"]["topic"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(topics.len(), HELP.split("\n## ").skip(1).count());
        for topic in topics {
            let text = help(topic.as_str().unwrap()).unwrap();
            assert!(text.as_str().unwrap().len() > 100);
        }
        assert!(help("unknown").is_none());
    }

    #[test]
    fn a_malformed_ledger_or_error_cannot_leave_the_adapter() {
        for (field, value) in [
            ("ok", serde_json::json!(false)),
            ("error", serde_json::json!({"message":"untrusted"})),
            ("content_trust", serde_json::json!("trusted")),
            ("calls", serde_json::json!([{"op":"unknown","ok":true}])),
            (
                "calls",
                serde_json::json!([{"op":"ping","ok":true,"bytes":1}]),
            ),
            (
                "calls",
                serde_json::json!([{"op":"input","ok":true,"text":"secret"}]),
            ),
        ] {
            let mut report = Report::default().finish(Ok(Value::Null));
            report[field] = value;
            let result = response(report);
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content.unwrap()["error"]["code"],
                "internal"
            );
        }
    }
}
