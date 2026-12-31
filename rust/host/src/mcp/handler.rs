//! MCP `tools/list` and `tools/call`. Policy lives in `Adapter`; this file only translates.
use super::{Adapter, catalog};
use rmcp::{
    ErrorData, ServerHandler,
    model::*,
    service::{RequestContext, RoleServer},
};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use windows_tools_core::{Response, RpcError, RpcResult, Target, Toolset};

/// `_meta` key carrying the connector-selected target (vendor-prefixed per MCP `_meta` rules).
pub const TARGET_META: &str = "windows-tools/target";

const INSTRUCTIONS: &str = "Commands on a Windows session. Listing tools grants nothing: a connector holds a lease of a few seconds through /connector/control and renews it, and a command runs only while it is held. Nothing is replayed: after a lost reply, check what happened before running a command again.";

#[derive(Clone)]
pub struct Handler {
    pub adapter: Arc<Adapter>,
}

impl ServerHandler for Handler {
    fn get_tool(&self, name: &str) -> Option<Tool> {
        catalog::TOOLS
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
            .or_else(|| {
                let listed = self.adapter.browser.as_ref()?.listed()?;
                catalog::relayed(listed.iter().find(|tool| tool["name"] == name)?)
            })
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = catalog::TOOLS.clone();
        // Tools that cannot be listed are left out; the host's own still work. The list kept from
        // before needs nothing started. Without one, listing starts their server, which happens
        // only under the lease, as a call does.
        if let Some(relay) = self.adapter.browser.clone() {
            let toolset = self.adapter.tools.clone();
            let listed = tokio::task::spawn_blocking(move || {
                if let Some(listed) = relay.listed() {
                    return Some(listed);
                }
                let epoch = toolset.lease.epoch();
                if !toolset.lease.owns(epoch) {
                    return None;
                }
                let stop = || !toolset.lease.owns(epoch);
                relay.tools(&stop).ok()
            })
            .await;
            if let Ok(Some(listed)) = listed {
                tools.extend(listed.iter().filter_map(catalog::relayed));
            }
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let tools = self.adapter.tools.clone();
        let selected = selected_target(&ctx.meta)?;
        let args = Value::Object(request.arguments.unwrap_or_default());
        let name = request.name.to_string();
        let result = match (name.as_str(), own(&name)) {
            (catalog::DESCRIBE, _) => Ok(tools.describe()),
            (_, Some(call)) => {
                cancellable(ctx.ct.cancelled(), move |left| {
                    call(&tools, args, selected, left)
                })
                .await
            }
            _ => match self.adapter.browser.clone() {
                Some(relay) if relay.owns(&name) => {
                    cancellable(ctx.ct.cancelled(), move |left| {
                        tools.gated(selected, left, |stop| relay.call(&name, args, stop))
                    })
                    .await
                }
                _ => return Err(ErrorData::invalid_params("Unknown Windows tool.", None)),
            },
        };
        Ok(tool_result(ctx.id.to_string(), result))
    }
}

/// One of the host's own tools that run under the lease: what the toolset does for its arguments
/// and target, until `left` says the caller stopped waiting.
type Own = fn(&Toolset, Value, Option<Target>, &AtomicBool) -> RpcResult;
pub(super) fn own(name: &str) -> Option<Own> {
    Some(match name {
        catalog::EXEC_RUN => |tools, args, target, left| tools.run(args, target, left),
        catalog::EXEC_PARSE => |tools, args, target, left| tools.parse(args, target, left),
        catalog::FILE_READ => |tools, args, target, left| tools.read_file(args, target, left),
        catalog::FILE_WRITE => |tools, args, target, left| tools.write_file(args, target, left),
        catalog::FILE_LIST => |tools, args, target, left| tools.list_files(args, target, left),
        catalog::SCREEN_WINDOWS => |tools, _, target, left| tools.read_windows(target, left),
        catalog::SCREEN_ELEMENTS => |tools, _, target, left| tools.read_elements(target, left),
        catalog::SCREEN_AT => |tools, args, target, left| tools.read_at(args, target, left),
        catalog::SCREEN_SELECTION => |tools, _, target, left| tools.read_selection(target, left),
        _ => return None,
    })
}

/// Runs a call off the async threads. MCP cancels a call when its response stream closes, as
/// when a client stops waiting: only that call is stopped, and the lease stays.
async fn cancellable(
    cancelled: impl Future<Output = ()>,
    work: impl FnOnce(&AtomicBool) -> RpcResult + Send + 'static,
) -> RpcResult {
    let left = Arc::new(AtomicBool::new(false));
    let seen = left.clone();
    let running = tokio::task::spawn_blocking(move || work(&seen));
    tokio::select! {
        result = running => result.unwrap_or_else(|_| {
            Err(RpcError::unknown("internal_error", "The outcome is unknown."))
        }),
        _ = cancelled => {
            left.store(true, Ordering::SeqCst);
            Err(RpcError::unknown("cancelled", "Cancelled; check what happened before running it again."))
        }
    }
}

fn selected_target(meta: &RequestMetaObject) -> Result<Option<Target>, ErrorData> {
    meta.get(TARGET_META)
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|_| ErrorData::invalid_params("Invalid target metadata.", None))
}

/// The host's envelope as structured content; a failed call also sets `isError`.
fn tool_result(id: String, result: RpcResult) -> CallToolResponse {
    let response = Response::new(id, result);
    let failed = response.error.is_some();
    let value = serde_json::to_value(response).expect("response");
    if failed {
        CallToolResult::structured_error(value)
    } else {
        CallToolResult::structured(value)
    }
    .into()
}
