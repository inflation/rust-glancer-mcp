use rmcp::model::*;
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};

use crate::{catalog, host};

struct Bridge;
impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tool = Tool::new(
            "inspect_rust",
            "Inspect saved Rust sources in a Cargo workspace. Call operations for live provider support and arguments. Positions are one-based UTF-16. Edit operations return previews.",
            catalog::schema().as_object().unwrap().clone(),
        );
        tool.output_schema = Some(
            json!({"type":"object","additionalProperties":true})
                .as_object()
                .unwrap()
                .clone()
                .into(),
        );
        tool.annotations = Some(ToolAnnotations::new().read_only(true));
        Ok(ListToolsResult::with_all_items(vec![tool]))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name != "inspect_rust" {
            return Err(ErrorData::invalid_params("Unknown tool", None));
        }
        let args = Value::Object(request.arguments.unwrap_or_default());
        let expiry = std::time::Instant::now() + crate::request::LIMIT;
        let result = tokio::task::spawn_blocking(move || {
            let ctx = crate::request::Request::new(
                expiry.saturating_duration_since(std::time::Instant::now()),
                || context.ct.is_cancelled(),
            );
            host::query_until(args, &ctx)
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        Ok(match result {
            Ok(v) => CallToolResult::structured(v),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
        .into())
    }
}
pub fn run() -> anyhow::Result<()> {
    crate::workspace::enable_client_cache();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            Bridge
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
            Ok(())
        })
}
