use std::sync::{Arc, Mutex, MutexGuard};

use libmcp::RenderMode;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::lease::{ClaimError, ClaimGuard, ClaimRecord, ClaimStatus, ClaimStore};

#[derive(Clone)]
pub(crate) struct CpuClaimServer {
    store: ClaimStore,
    owned: Arc<Mutex<Option<ClaimGuard>>>,
    tool_router: rmcp::handler::server::tool::ToolRouter<Self>,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RenderArgs {
    #[serde(default)]
    render: RenderMode,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClaimArgs {
    #[schemars(
        description = "Short freeform account of the experiment or measurement requiring priority lanes.",
        length(min = 1, max = 240)
    )]
    purpose: String,
    #[serde(default)]
    render: RenderMode,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum ClaimState {
    Free,
    Claimed,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ClaimOwnerOutput {
    pid: u32,
    acquired_at_unix_ms: u64,
    purpose: String,
    this_server: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ClaimOutput {
    state: ClaimState,
    owner: Option<ClaimOwnerOutput>,
}

#[tool_router]
impl CpuClaimServer {
    fn new(store: ClaimStore) -> Self {
        Self {
            store,
            owned: Arc::new(Mutex::new(None)),
            tool_router: Self::tool_router(),
        }
    }

    fn lock_owned(&self) -> Result<MutexGuard<'_, Option<ClaimGuard>>, McpError> {
        self.owned.lock().map_err(|_| {
            McpError::internal_error("CPU claim owner lock is poisoned".to_owned(), None)
        })
    }

    fn inspect(&self) -> Result<ClaimOutput, McpError> {
        if let Some(guard) = self.lock_owned()?.as_ref() {
            return Ok(claimed_output(Some(guard.record().clone()), true));
        }
        self.store
            .status()
            .map(status_output)
            .map_err(internal_error)
    }

    #[tool(
        name = "cpu.claim",
        description = "Exclusively claim the externally configured priority CPU lanes for this Codex instance. The kernel releases the claim if the MCP process dies.",
        annotations(
            title = "Claim priority CPU lanes",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = output_schema::<ClaimOutput>()
    )]
    async fn claim(
        &self,
        Parameters(args): Parameters<ClaimArgs>,
    ) -> Result<CallToolResult, McpError> {
        let mut owned = self.lock_owned()?;
        if let Some(guard) = owned.as_ref() {
            if guard.record().purpose != libmcp::collapse_inline_whitespace(&args.purpose) {
                return Err(McpError::invalid_request(
                    "this Codex instance already owns the priority lanes for another purpose; release before changing purpose".to_owned(),
                    None,
                ));
            }
            return render(
                claimed_output(Some(guard.record().clone()), true),
                args.render,
            );
        }

        match self.store.acquire(&args.purpose) {
            Ok(guard) => {
                let output = claimed_output(Some(guard.record().clone()), true);
                *owned = Some(guard);
                render(output, args.render)
            }
            Err(ClaimError::Occupied(record)) => Err(McpError::invalid_request(
                occupied_message(record.as_ref()),
                record.and_then(|record| serde_json::to_value(record).ok()),
            )),
            Err(error) => Err(internal_error(error)),
        }
    }

    #[tool(
        name = "cpu.status",
        description = "Report whether the priority CPU lanes are free or claimed and identify the live claimant when available.",
        annotations(
            title = "Read priority CPU claim",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = output_schema::<ClaimOutput>()
    )]
    async fn status(
        &self,
        Parameters(args): Parameters<RenderArgs>,
    ) -> Result<CallToolResult, McpError> {
        render(self.inspect()?, args.render)
    }

    #[tool(
        name = "cpu.release",
        description = "Release this Codex instance's priority CPU claim. A process cannot release another instance's claim.",
        annotations(
            title = "Release priority CPU lanes",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = output_schema::<ClaimOutput>()
    )]
    async fn release(
        &self,
        Parameters(args): Parameters<RenderArgs>,
    ) -> Result<CallToolResult, McpError> {
        let guard = self.lock_owned()?.take();
        if guard.is_some() {
            drop(guard);
            return render(free_output(), args.render);
        }
        match self.store.status().map_err(internal_error)? {
            ClaimStatus::Free => render(free_output(), args.render),
            ClaimStatus::Claimed(record) => Err(McpError::invalid_request(
                format!(
                    "priority lanes are owned by another Codex instance; {}",
                    occupied_message(record.as_ref())
                ),
                record.and_then(|record| serde_json::to_value(record).ok()),
            )),
        }
    }
}

#[tool_handler]
impl ServerHandler for CpuClaimServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "Use cpu.claim only while work requires the externally configured priority CPU lanes; release when that work ends. cpu.status is advisory machine coordination, not an experiment protocol."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: "cpu-claim".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

pub(crate) async fn serve(store: ClaimStore) -> Result<(), Box<dyn std::error::Error>> {
    let service = CpuClaimServer::new(store).serve(stdio()).await?;
    let _reason = service.waiting().await?;
    Ok(())
}

pub(crate) fn render_status(status: ClaimStatus) -> String {
    porcelain(&status_output(status))
}

fn status_output(status: ClaimStatus) -> ClaimOutput {
    match status {
        ClaimStatus::Free => free_output(),
        ClaimStatus::Claimed(record) => claimed_output(record, false),
    }
}

fn free_output() -> ClaimOutput {
    ClaimOutput {
        state: ClaimState::Free,
        owner: None,
    }
}

fn claimed_output(record: Option<ClaimRecord>, this_server: bool) -> ClaimOutput {
    ClaimOutput {
        state: ClaimState::Claimed,
        owner: record.map(|record| ClaimOwnerOutput {
            pid: record.pid,
            acquired_at_unix_ms: record.acquired_at_unix_ms,
            purpose: record.purpose,
            this_server,
        }),
    }
}

fn render(output: ClaimOutput, mode: RenderMode) -> Result<CallToolResult, McpError> {
    match mode {
        RenderMode::Porcelain => Ok(CallToolResult::success(vec![Content::text(porcelain(
            &output,
        ))])),
        RenderMode::Json => serde_json::to_value(output)
            .map(|value| CallToolResult {
                content: Vec::new(),
                structured_content: Some(value),
                is_error: Some(false),
                meta: None,
            })
            .map_err(internal_error),
    }
}

fn porcelain(output: &ClaimOutput) -> String {
    let Some(owner) = output.owner.as_ref() else {
        return match output.state {
            ClaimState::Free => "priority lanes free".to_owned(),
            ClaimState::Claimed => "priority lanes claimed | owner metadata unavailable".to_owned(),
        };
    };
    format!(
        "priority lanes claimed | owner={} | pid={} | since_ms={} | purpose={}",
        if owner.this_server {
            "this Codex"
        } else {
            "other"
        },
        owner.pid,
        owner.acquired_at_unix_ms,
        owner.purpose
    )
}

fn occupied_message(record: Option<&ClaimRecord>) -> String {
    record.map_or_else(
        || "priority lanes are already claimed; owner metadata is unavailable".to_owned(),
        |record| {
            format!(
                "priority lanes are already claimed by pid {} for `{}`",
                record.pid, record.purpose
            )
        },
    )
}

fn output_schema<T: JsonSchema + 'static>() -> Arc<rmcp::model::JsonObject> {
    rmcp::handler::server::tool::schema_for_output::<T>().unwrap_or_default()
}

fn internal_error(error: impl std::fmt::Display) -> McpError {
    McpError::internal_error(format!("CPU claim operation failed: {error}"), None)
}
