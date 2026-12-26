//! Requests that stay in flight and bounded waits that several MCP test targets share.

use std::path::Path;

use crate::support::calls::{Client, arguments};
use anyhow::Result;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

pub const LIGHT_REQUEST_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

pub async fn wait_for_file(path: &Path) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("{} never appeared", path.display()))
}

/// Sends a `search_classes` request and returns a task awaiting its result. The request is
/// sent before this returns, so later requests reach the server after it.
pub async fn spawn_search(
    client: &Client,
    project: &Path,
) -> Result<tokio::task::JoinHandle<Result<Value>>> {
    let handle = client
        .send_cancellable_request(
            rmcp::model::ClientRequest::CallToolRequest(rmcp::model::CallToolRequest::new(
                CallToolRequestParams::new("search_classes").with_arguments(arguments(json!({
                    "project_path": project.display().to_string(),
                    "query": "One",
                }))),
            )),
            rmcp::service::PeerRequestOptions::no_options(),
        )
        .await?;
    Ok(tokio::spawn(async move {
        match handle.await_response().await? {
            rmcp::model::ServerResult::CallToolResult(result) => result
                .structured_content
                .ok_or_else(|| anyhow::anyhow!("missing structured content")),
            other => Err(anyhow::anyhow!("unexpected response {other:?}")),
        }
    }))
}

pub async fn within_budget<T>(
    what: &str,
    future: impl std::future::Future<Output = T>,
) -> Result<T> {
    tokio::time::timeout(LIGHT_REQUEST_BUDGET, future)
        .await
        .map_err(|_| anyhow::anyhow!("{what} did not respond while heavy work was blocked"))
}
