use std::{sync::Arc, time::Duration};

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

use crate::claim::{ClaimRecord, ClaimStatus, ClaimSystem, DEFAULT_WAIT_SECONDS, MAX_WAIT_SECONDS};

#[derive(Clone)]
pub(crate) struct CpuClaimServer {
    system: ClaimSystem,
    tool_router: rmcp::handler::server::tool::ToolRouter<Self>,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RenderArgs {
    #[serde(default)]
    render: RenderMode,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    #[serde(default = "default_wait_seconds")]
    #[schemars(
        description = "Maximum seconds to wait. Defaults to 1800 seconds.",
        range(min = 1, max = 7200)
    )]
    timeout_seconds: u64,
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
    active_since_unix_ms: u64,
    process_count: usize,
    purpose: String,
    representative_pid: Option<u32>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct ClaimOutput {
    state: ClaimState,
    owner: Option<ClaimOwnerOutput>,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
enum WaitOutcome {
    Free,
    TimedOut,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
struct WaitOutput {
    outcome: WaitOutcome,
    timeout_seconds: u64,
    owner: Option<ClaimOwnerOutput>,
}

#[tool_router]
impl CpuClaimServer {
    fn new(system: ClaimSystem) -> Self {
        Self {
            system,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "cpu.status",
        description = "Report whether the fixed priority-CPU scope exists and summarize its live process tree.",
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
        let status = self.system.status().await.map_err(internal_error)?;
        render(status_output(status), args.render)
    }

    #[tool(
        name = "cpu.wait",
        description = "Sleep until the priority-CPU scope disappears or the timeout elapses. Defaults to 1800 seconds; this is not a reservation.",
        annotations(
            title = "Wait for free priority CPUs",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = output_schema::<WaitOutput>()
    )]
    async fn wait(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, McpError> {
        if !(1..=MAX_WAIT_SECONDS).contains(&args.timeout_seconds) {
            return Err(McpError::invalid_params(
                format!("timeout_seconds must be between 1 and {MAX_WAIT_SECONDS}"),
                None,
            ));
        }
        let status = self
            .system
            .wait_until_free(Duration::from_secs(args.timeout_seconds))
            .await
            .map_err(internal_error)?;
        render(wait_output(status, args.timeout_seconds), args.render)
    }
}

#[allow(
    clippy::unused_async_trait_impl,
    reason = "the tool_handler macro emits async protocol methods"
)]
#[tool_handler]
impl ServerHandler for CpuClaimServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "Inspect with cpu.status. Use one cpu.wait call instead of polling. Run protected work with `cpu-claim run --purpose TEXT -- COMMAND...`; it waits and owns the claim for exactly the live cgroup lifetime. cpu.wait is not a reservation."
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

pub(crate) async fn serve(system: ClaimSystem) -> Result<(), Box<dyn std::error::Error>> {
    let service = CpuClaimServer::new(system).serve(stdio()).await?;
    let _reason = service.waiting().await?;
    Ok(())
}

pub(crate) fn render_status(status: ClaimStatus) -> String {
    status_output(status).porcelain()
}

fn status_output(status: ClaimStatus) -> ClaimOutput {
    match status {
        ClaimStatus::Free => ClaimOutput {
            state: ClaimState::Free,
            owner: None,
        },
        ClaimStatus::Claimed(record) => ClaimOutput {
            state: ClaimState::Claimed,
            owner: Some(record.into()),
        },
    }
}

fn wait_output(status: ClaimStatus, timeout_seconds: u64) -> WaitOutput {
    match status {
        ClaimStatus::Free => WaitOutput {
            outcome: WaitOutcome::Free,
            timeout_seconds,
            owner: None,
        },
        ClaimStatus::Claimed(record) => WaitOutput {
            outcome: WaitOutcome::TimedOut,
            timeout_seconds,
            owner: Some(record.into()),
        },
    }
}

impl From<ClaimRecord> for ClaimOwnerOutput {
    fn from(record: ClaimRecord) -> Self {
        Self {
            active_since_unix_ms: record.active_since_unix_ms,
            process_count: record.process_count,
            purpose: record.purpose,
            representative_pid: record.representative_pid,
        }
    }
}

trait Porcelain {
    fn porcelain(&self) -> String;
}

fn render<T: Porcelain + Serialize>(
    output: T,
    mode: RenderMode,
) -> Result<CallToolResult, McpError> {
    match mode {
        RenderMode::Porcelain => Ok(CallToolResult::success(vec![Content::text(
            output.porcelain(),
        )])),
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

impl Porcelain for ClaimOutput {
    fn porcelain(&self) -> String {
        self.owner.as_ref().map_or_else(
            || "priority lanes free".to_owned(),
            |owner| format!("priority lanes claimed | {}", owner.porcelain()),
        )
    }
}

impl Porcelain for WaitOutput {
    fn porcelain(&self) -> String {
        match (&self.outcome, &self.owner) {
            (WaitOutcome::Free, _) => "priority lanes free".to_owned(),
            (WaitOutcome::TimedOut, Some(owner)) => format!(
                "wait timed out after {}s | {}",
                self.timeout_seconds,
                owner.porcelain()
            ),
            (WaitOutcome::TimedOut, None) => {
                format!("wait timed out after {}s", self.timeout_seconds)
            }
        }
    }
}

impl ClaimOwnerOutput {
    fn porcelain(&self) -> String {
        let pid = self
            .representative_pid
            .map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
        format!(
            "pid={pid} | processes={} | since_ms={} | purpose={}",
            self.process_count, self.active_since_unix_ms, self.purpose
        )
    }
}

fn output_schema<T: JsonSchema + 'static>() -> Arc<rmcp::model::JsonObject> {
    rmcp::handler::server::tool::schema_for_output::<T>().unwrap_or_default()
}

fn internal_error(error: impl std::fmt::Display) -> McpError {
    McpError::internal_error(format!("CPU claim operation failed: {error}"), None)
}

const fn default_wait_seconds() -> u64 {
    DEFAULT_WAIT_SECONDS
}
