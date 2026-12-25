use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::failure_hook::ports::RequestStatus;

use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};

use super::error::DecisionsRouteError;

// LiteLLM's route_type for each pair of paths, as the router's call type table names it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionRoute {
    SystemOne,
    Decisions,
}

impl DecisionRoute {
    #[must_use]
    pub const fn call_type(self) -> CallType {
        match self {
            Self::SystemOne => CallType::Asystemone,
            Self::Decisions => CallType::Adecisions,
        }
    }
}

pub struct PreparationInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call RequestData,
    pub request: &'call Parts,
    pub route: DecisionRoute,
}

pub struct PreCallInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call RequestData,
    pub route: DecisionRoute,
}

// the during-call hook edits self.data while route_request runs, so dispatch writes those edits back for the post-call hook
pub struct DispatchInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call mut RequestData,
    pub route: DecisionRoute,
    pub request: &'call Parts,
    pub logging: &'call Arc<Mutex<LoggingState>>,
}

// what preparation hands on: the data the pre-call hook gets, the call id its log row already has, the key and version values the success headers read, and the pre-call logging object
pub struct PreparedDecision {
    pub data: RequestData,
    pub call_id: String,
    pub key: KeyHeaderView,
    pub version: Option<String>,
    // litellm_logging_obj, which dispatch lends to litellm.adecisions and the exception handler reads the model id from
    pub logging: Arc<Mutex<LoggingState>>,
}

// what dispatch answers with and the post-call hook hands on: the provider's response, the hidden params the success headers read, and the live logging view the router wrote the deployment into during dispatch
pub struct DispatchAnswer {
    pub response: Json,
    pub hidden_params: JsonMap,
    pub logging: Option<LoggingHeaderView>,
}

pub struct ExceptionInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call RequestData,
    pub error: DecisionsRouteError,
    pub route: DecisionRoute,
    pub request: &'call Parts,
    // the pre-call logging object once preparation made one
    pub logging: Option<&'call Mutex<LoggingState>>,
}

pub struct SuccessHookInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call mut RequestData,
    pub call_id: &'call str,
    pub answer: &'call DispatchAnswer,
}

pub struct ResponseHeadersInput<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub data: &'call RequestData,
    pub response: &'call Json,
    pub request_headers: &'call HeaderMap,
}

// The two pre-dispatch stages keep one port so the state holds the handles B085's route state holds
#[async_trait]
pub trait DecisionPreparation: Send + Sync {
    async fn prepare(
        &self,
        input: PreparationInput<'_>,
    ) -> Result<PreparedDecision, DecisionsRouteError>;

    async fn pre_call_hook(
        &self,
        input: PreCallInput<'_>,
    ) -> Result<RequestData, DecisionsRouteError>;
}

// route_request raises the server's own exception types, so dispatch answers its failures through the shared handler itself
#[async_trait]
pub trait DecisionDispatch: Send + Sync {
    async fn dispatch(&self, input: DispatchInput<'_>) -> Result<DispatchAnswer, Box<Response>>;
}

// B8394's post-call hooks over the dispatch answer with B8395's status write; B8634 implements it through B8399's ProxyLogging
#[async_trait]
pub trait DecisionHooks: Send + Sync {
    // LiteLLM writes the success row before the post-call hook runs, so the route calls this first
    fn update_request_status(&self, call_id: &str, status: RequestStatus);

    async fn post_call_success_hook(
        &self,
        input: SuccessHookInput<'_>,
    ) -> Result<DispatchAnswer, DecisionsRouteError>;

    // ast-grep-ignore: no-long-names - LiteLLM's hook name
    async fn post_call_response_headers_hook(&self, input: ResponseHeadersInput<'_>) -> HeaderMap;
}

// B8395's failure hook followed by B003's ProxyException serialization, shared by every failure path
#[async_trait]
pub trait SharedExceptionHandler: Send + Sync {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response;
}

#[derive(Clone)]
pub struct DecisionsRouteState {
    pub preparation: Arc<dyn DecisionPreparation>,
    pub dispatch: Arc<dyn DecisionDispatch>,
    pub hooks: Arc<dyn DecisionHooks>,
    pub exception_handler: Arc<dyn SharedExceptionHandler>,
    pub timing: DetailedTiming,
}
