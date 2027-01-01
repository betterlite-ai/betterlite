use async_trait::async_trait;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::pre_call::route_type::RouteType;

// the four interaction operations, one per LiteLLM handler; the processing picks its call by this
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Create,
    Get,
    Delete,
    Cancel,
}

impl Operation {
    // each handler reports its own route_type to base_process_llm_request
    #[must_use]
    pub const fn route(self) -> RouteType {
        match self {
            Self::Create => RouteType::CreateInteraction,
            Self::Get => RouteType::GetInteraction,
            Self::Delete => RouteType::DeleteInteraction,
            Self::Cancel => RouteType::CancelInteraction,
        }
    }
}

// what base_process_llm_request reads per call, after the route's pre-call step
pub struct InteractionCall<'call> {
    pub data: &'call Object,
    pub logging: LoggingState,
    pub request: &'call Parts,
    pub key: &'call UserAPIKeyAuth,
    pub operation: Operation,
    // the model the client named before an alias rewrote it, which the answer's model field returns
    pub client_model: Option<&'call str>,
    pub version: &'call str,
}

// LiteLLM's base_process_llm_request and _handle_llm_api_exception for the interaction routes
#[async_trait]
pub trait InteractionProcessing: Send + Sync {
    async fn process(&self, call: InteractionCall<'_>) -> Result<Response, LlmApiFailure>;

    async fn handle_exception(
        &self,
        failure: LlmApiFailure,
        data: &Object,
        key: &UserAPIKeyAuth,
    ) -> Response;
}
