//! Tool calls through the STDIO client and the assertions on their results.

use std::path::Path;

use anyhow::Result;
use rmcp::{RoleClient, model::CallToolRequestParams, service::RunningService};
use serde_json::{Map, Value};

pub type Client = RunningService<RoleClient, ()>;

/// A value that test projects put where no tool result may repeat it.
pub const SECRET_MARKER: &str = "synthetic-secret-marker";

pub fn arguments(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("tool arguments must be a JSON object")
        .clone()
}

/// The structured content of a successful tool result.
pub fn structured(result: rmcp::model::CallToolResult) -> Value {
    assert_eq!(result.is_error, Some(false));
    result
        .structured_content
        .expect("tool should return structured content")
}

pub async fn call(client: &Client, tool: &str, value: Value) -> Result<Value> {
    Ok(structured(
        client
            .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments(value)))
            .await?,
    ))
}

/// The text of the MCP protocol error of a call, which starts with its JSON-RPC code.
pub async fn call_error(client: &Client, tool: &str, value: Value) -> String {
    client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments(value)))
        .await
        .expect_err("the tool call must fail")
        .to_string()
}

pub fn assert_no_secret_or_host_path(value: &Value, project: &Path) {
    let text = value.to_string();
    assert!(!text.contains(SECRET_MARKER), "{text}");
    assert!(!text.contains(project.to_string_lossy().as_ref()), "{text}");
}
