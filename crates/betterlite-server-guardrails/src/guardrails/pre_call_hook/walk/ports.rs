use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::PreCallReturn;

// LiteLLM's guardrails_only and skip_guardrails flags; one enum makes their forbidden pair unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreCallMode {
    Full,
    GuardrailsOnly,
    SkipGuardrails,
}

pub struct PreCallRequest<'call> {
    pub call_type: HookCallType,
    pub mode: PreCallMode,
    pub endpoint_type: EndpointType,
    // None when no logging object was built for the call, which LiteLLM's prompt check also requires
    pub logging: Option<&'call mut LoggingState>,
}

// B8395's ProxyAlerts; B8399 wires it over SlackAlerting
pub trait AlertHooks: Send + Sync {
    fn start_hanging_request_check(&self, data: Option<JsonMap>);
}

// LiteLLM's _PROXY_MaxParallelRequestsHandler_v3, the one pre-call hook that reads the endpoint type
#[async_trait]
pub trait EndpointPreCallHook: Send + Sync {
    async fn pre_call_with_endpoint(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
        endpoint_type: EndpointType,
    ) -> Result<PreCallReturn, ProxyHookError>;
}

pub struct PreCallServiceEvent<'event> {
    pub class_name: &'event str,
    pub duration: Duration,
    pub start_time: SystemTime,
    pub end_time: SystemTime,
    pub user_api_key_dict: Option<&'event UserAPIKeyAuth>,
}

// LiteLLM's service_logging_obj.async_service_success_hook for ServiceTypes.PROXY_PRE_CALL
#[async_trait]
pub trait PreCallServiceLogging: Send + Sync {
    async fn async_service_success_hook(&self, event: PreCallServiceEvent<'_>);
}

// LiteLLM only reports a callback whose span is non-negligible, and 0.01 s exactly stays silent
pub(super) const SERVICE_EVENT_THRESHOLD: Duration = Duration::from_millis(10);
