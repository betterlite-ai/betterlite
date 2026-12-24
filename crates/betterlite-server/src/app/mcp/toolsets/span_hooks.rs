mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_server_management::management_effects::wrapper::SystemClock;
use betterlite_server_management::management_payload::otel_span::ManagementSpanTransport as _;
use betterlite_server_mcp::mcp_toolsets_and_sessions::SpanEffects;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::{ManagementSpanHooks, SpanHookKind};

use crate::app::callbacks::telemetry::ManagementTelemetry;
use crate::state::ServerState;

// The configured legacy otel logger as the MCP routes' span hooks; B9950's session routes take the same pair
pub struct TelemetrySpanHooks {
    pub telemetry: Arc<ManagementTelemetry>,
}

// the exporter the telemetry builds never leaves it, so a test cannot read the span this body emits
#[async_trait]
impl ManagementSpanHooks for TelemetrySpanHooks {
    #[cfg_attr(test, mutants::skip)]
    async fn record(
        &self,
        kind: SpanHookKind,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) {
        let Ok(()) = (match kind {
            SpanHookKind::Success => self.telemetry.success_hook(payload, parent).await,
            SpanHookKind::Failure => self.telemetry.failure_hook(payload, parent).await,
        });
    }
}

// LiteLLM sends a management span only through its legacy otel logger, so no logger means no hooks
#[must_use]
pub fn span_effects(state: &ServerState) -> SpanEffects {
    let loggers = &state.callback_loggers;
    let hooks = loggers.management.as_ref().map(|telemetry| {
        let hooks: Arc<dyn ManagementSpanHooks> = Arc::new(TelemetrySpanHooks {
            telemetry: Arc::clone(telemetry),
        });
        hooks
    });
    SpanEffects {
        hooks,
        otel_v2_enabled: loggers.otel_v2_enabled,
        clock: Arc::new(SystemClock),
    }
}
