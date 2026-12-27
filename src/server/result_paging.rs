//! Deferred results: an oversized tool result is stored and replaced by a marker, and
//! `read_tool_result_page` reads it back.

use std::{sync::Arc, sync::MutexGuard, time::Instant};

use rmcp::{
    ErrorData, handler::server::router::tool::ToolRouter, handler::server::wrapper::Parameters,
    model::CallToolResponse, tool, tool_router,
};

use super::MavenMcpServer;
use super::requests::ResultPageRequest;
use super::response_limit::{
    Json, READ_PAGE_TOOL, ToolResultPage, decode_cursor, deferrable_output_schema, deferred_marker,
    fit_page, fits_response, invalid_cursor, result_preview, result_too_large, structured_result,
    unavailable_result,
};
use super::result_store::ResultStore;
use crate::config::Config;

/// The serialization budget of one tool result: a result that fits one response is never
/// rejected, and a larger one must fit the result store.
pub(super) fn result_serialization_limit(config: &Config) -> usize {
    config
        .max_mcp_result_cache_bytes
        .max(config.max_mcp_response_bytes)
}

/// Every tool except the pager may return a deferred result marker instead of its result.
pub(super) fn deferrable_tool_router(
    mut router: ToolRouter<MavenMcpServer>,
) -> ToolRouter<MavenMcpServer> {
    for route in router.map.values_mut() {
        if route.attr.name == READ_PAGE_TOOL {
            continue;
        }
        if let Some(schema) = &route.attr.output_schema {
            route.attr.output_schema = Some(Arc::new(deferrable_output_schema(schema)));
        }
    }
    router
}

impl MavenMcpServer {
    fn lock_results(&self) -> Result<MutexGuard<'_, ResultStore>, ErrorData> {
        self.results
            .lock()
            .map_err(|_| ErrorData::internal_error("result store is poisoned", None))
    }

    /// Returns a result whose complete serialization fits `MAX_MCP_RESPONSE_BYTES`
    /// unchanged. A larger result is stored for the call's canonical project and replaced by
    /// a deferred result marker; a result that cannot be stored is a resource-limit error.
    pub(super) fn bound_response(
        &self,
        tool: &str,
        project_path: Option<&str>,
        response: CallToolResponse,
    ) -> Result<CallToolResponse, ErrorData> {
        let CallToolResponse::Complete(result) = response else {
            return Ok(response);
        };
        let limit = self.config.max_mcp_response_bytes;
        // Pages are fitted to the limit when they are built.
        if tool == READ_PAGE_TOOL || fits_response(&result, limit)? {
            return Ok(result.into());
        }
        let Some(structured) = result.structured_content else {
            return Err(ErrorData::internal_error(
                format!("the tool result exceeds MAX_MCP_RESPONSE_BYTES ({limit} bytes)"),
                None,
            ));
        };
        let preview = result_preview(&structured);
        // The same compact text rmcp places in `content`, so pages rebuild it byte for byte.
        let json = structured.to_string();
        drop(structured);
        let root = self.trusted_project_root(project_path.unwrap_or_default())?;
        let total_bytes = json.len();
        let (result_id, stored_results, retained_bytes) = {
            let mut results = self.lock_results()?;
            let result_id = results
                .insert(&root, json, Instant::now())
                .map_err(|too_large| result_too_large(too_large.limit))?;
            (result_id, results.len(), results.retained_bytes())
        };
        tracing::debug!(
            total_bytes,
            stored_results,
            retained_bytes,
            "tool result deferred"
        );
        let marker = structured_result(
            &deferred_marker(tool, result_id.clone(), total_bytes, Some(preview)),
            usize::MAX,
        )?;
        if fits_response(&marker, limit)? {
            return Ok(marker.into());
        }
        // A limit too small for the preview still has to fit the bare marker.
        Ok(structured_result(
            &deferred_marker(tool, result_id, total_bytes, None),
            usize::MAX,
        )?
        .into())
    }
}

#[tool_router(router = paging_tool_router, vis = "pub(super)")]
impl MavenMcpServer {
    #[tool(
        description = "Read the next page of a tool result that was returned as a deferred_result marker because it exceeded MAX_MCP_RESPONSE_BYTES. Pass the project_path of the original call and the marker's result_id; omit cursor for the first page, then pass each returned next_cursor until complete is true. Concatenating the fragment values in order yields the original structured JSON exactly. Results live only in this server process; each successful page read extends the result's expiry to 300 seconds from that read, up to 1800 seconds after it was stored.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    async fn read_tool_result_page(
        &self,
        Parameters(request): Parameters<ResultPageRequest>,
    ) -> Result<Json<ToolResultPage>, ErrorData> {
        let root = self.trusted_project_root(&request.project_path)?;
        // One instant for lookup and renewal, so a read that was valid at lookup always renews.
        let read_at = Instant::now();
        let json = self
            .lock_results()?
            .get(&request.result_id, &root, read_at)
            .ok_or_else(unavailable_result)?;
        let offset = match request.cursor.as_deref() {
            None => 0,
            Some(cursor) => {
                decode_cursor(&request.result_id, cursor, &json).ok_or_else(invalid_cursor)?
            }
        };
        let page = fit_page(
            &json,
            offset,
            &request.result_id,
            self.config.max_mcp_response_bytes,
        )
        .map_err(|_| {
            ErrorData::internal_error(
                "MAX_MCP_RESPONSE_BYTES is too small for a result page",
                None,
            )
        })?;
        // A successful read keeps the result alive for the next page.
        self.lock_results()?
            .extend(&request.result_id, &root, read_at);
        Ok(Json(page))
    }
}
