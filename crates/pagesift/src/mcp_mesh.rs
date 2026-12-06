//! MCP `pagesift_mesh` handler delegating to `Engine::mesh`.

use std::sync::Arc;

use pagesift_api::Engine;
use pagesift_mcp::{BoxFuture, ToolContext, ToolDef, ToolHandler, ToolOutput, ToolResult, tools};
use serde_json::{Map, Value};

pub(crate) struct MeshTool {
    pub(crate) engine: Arc<dyn Engine>,
}

impl ToolHandler for MeshTool {
    fn definition(&self) -> ToolDef {
        tools::mesh_def()
    }

    fn call(&self, args: Map<String, Value>, ctx: ToolContext) -> BoxFuture<'_, ToolResult> {
        Box::pin(async move {
            let client = crate::mcp::client_name(&ctx);
            let out = crate::audit::CLIENT
                .scope(client, self.engine.mesh(None, Value::Object(args)))
                .await
                .map_err(crate::mcp::tool_error)?;
            Ok(ToolOutput::json(out))
        })
    }
}
