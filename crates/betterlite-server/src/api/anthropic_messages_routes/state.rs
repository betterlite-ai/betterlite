use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_anthropic::api::messages_errors::decode::WireDecodeLimits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::types::Config;
use betterlite_core::api::claude_gateway_policy::ClaudeGatewayPolicyInput;
use betterlite_logging::logging_state::LoggingState;
use futures_util::stream::BoxStream;

use crate::api::anthropic_messages_routes::errors::diagnostics::MessagesDiagnostics;
use crate::api::anthropic_messages_routes::hooks::MessagesHooks;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::pipeline::MessagesPipeline;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::messages_call::MessagesCallParts;
use crate::pre_call::step_port::PreCall;
use crate::router_views::RouterViews;
use crate::server::ServerError;
use crate::shared_stream::call::{SharedCall, StreamAbort};
use crate::shared_stream::generator::DEFAULT_LIMITS;
use crate::shared_stream::sse::Emitted;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Authentication {
    Required,
    Optional,
}

// Everything the handler needs from config, snapshotted once when the router is built
pub(crate) struct MessagesSettings {
    pub(crate) strip_anthropic_total_tokens: bool,
    pub(crate) include_call_id_in_error_body: bool,
    pub(crate) gateway: ClaudeGatewayPolicyInput,
    pub(crate) keepalive: Option<PingSetting>,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) wire_limits: WireDecodeLimits,
    pub(crate) version: String,
    pub(crate) authentication: Authentication,
    pub(crate) max_response_size_mb: Option<f64>,
    pub(crate) diagnostics: Arc<dyn MessagesDiagnostics>,
}

impl MessagesSettings {
    #[must_use]
    pub(crate) fn from_config(config: &Config, diagnostics: Arc<dyn MessagesDiagnostics>) -> Self {
        Self {
            strip_anthropic_total_tokens: config
                .sections
                .anthropic_messages_routes
                .strip_anthropic_total_tokens,
            include_call_id_in_error_body: config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
            gateway: ClaudeGatewayPolicyInput::from(&config.sections.claude_gateway_policy),
            keepalive: config
                .sections
                .assistant_keepalive
                // ast-grep-ignore: no-long-names - mirrors LiteLLM's configuration key
                .sse_keepalive_ping_interval_seconds
                .clone(),
            detailed_timing: config.sections.detailed_timing,
            request_body: config.sections.request_body,
            wire_limits: DEFAULT_LIMITS,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            authentication: if config.general_settings.master_key.is_some() {
                Authentication::Required
            } else {
                Authentication::Optional
            },
            max_response_size_mb: config.sections.auth_request_policy.max_response_size_mb,
            diagnostics,
        }
    }
}

// The request's own state and the exit its success reaches, which a stream arms its deferred log over
pub(crate) struct StreamLog {
    pub(crate) state: Arc<Mutex<LoggingState>>,
    pub(crate) exit: SuccessExit,
}

// The shared generator a stream answer runs through; production builds one per stream, since its hooks read the callbacks when the stream starts
#[async_trait]
pub(crate) trait MessagesStreams: Send + Sync {
    async fn serve(
        &self,
        call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
        log: Option<StreamLog>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>>;
}

// The ports and settings the route state hands the pipeline, all of them replaceable in tests
pub(crate) struct MessagesRouteParts {
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) streams: Arc<dyn MessagesStreams>,
    pub(crate) calls: MessagesCallParts,
    // LiteLLM's llm_router is None until the config or the database sync installs one, so each request asks this slot; None keeps the routing for every request
    pub(crate) router_slot: Option<Arc<RouterViews>>,
    pub(crate) hooks: Arc<dyn MessagesHooks>,
    pub(crate) success: Result<SuccessExit, ServerError>,
    // the wrapper's failure exit over the one callback registry; None when its runtime did not build
    pub(crate) failure: Option<Arc<FailureExit>>,
}

impl MessagesRouteServices {
    #[must_use]
    pub(crate) fn new(parts: MessagesRouteParts, settings: MessagesSettings) -> Self {
        let shared_settings = Arc::new(settings);
        let pipeline = Arc::new(MessagesPipeline {
            pre_call: parts.pre_call,
            streams: parts.streams,
            calls: parts.calls,
            router_slot: parts.router_slot,
            hooks: parts.hooks,
            settings: Arc::clone(&shared_settings),
            success: parts.success,
            failure: parts.failure,
        });
        Self {
            pipeline,
            settings: shared_settings,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MessagesRouteServices {
    pub(crate) pipeline: Arc<MessagesPipeline>,
    pub(crate) settings: Arc<MessagesSettings>,
}
