//! MCP `pagesift_runtime` handler delegating to `Engine::runtime`.

use std::sync::Arc;

use pagesift_api::Engine;
use pagesift_mcp::{BoxFuture, ToolContext, ToolDef, ToolHandler, ToolOutput, ToolResult, tools};
use serde_json::{Map, Value};

pub(crate) struct RuntimeTool {
    pub(crate) engine: Arc<dyn Engine>,
}

impl ToolHandler for RuntimeTool {
    fn definition(&self) -> ToolDef {
        tools::runtime_def()
    }

    fn call(&self, args: Map<String, Value>, ctx: ToolContext) -> BoxFuture<'_, ToolResult> {
        Box::pin(async move {
            let client = crate::mcp::client_name(&ctx);
            let out = crate::audit::CLIENT
                .scope(client, self.engine.runtime(None, Value::Object(args)))
                .await
                .map_err(crate::mcp::tool_error)?;
            Ok(ToolOutput::json(out))
        })
    }
}
