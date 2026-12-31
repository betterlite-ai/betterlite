use std::iter;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_core::dispatch::llm_passthrough::error::{LlmPassthroughError, ModelBlockedError};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::EventStreamError;
use betterlite_server_passthrough::passthrough_processor::ExceptionMapper;
use betterlite_server_passthrough::passthrough_reply::error::ReplyError;
use betterlite_server_passthrough::passthrough_reply::gate::GateError;
use betterlite_server_passthrough::passthrough_reply::parts::PartsError;

use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::callbacks::post_call::PostCallHookError;
use crate::custom_headers::input::CustomHeadersError;
use crate::proxy_logging::state::ProxyLogging;

const BAD_REQUEST: u16 = 400;

// What _handle_llm_api_exception reads off self.data when the route's except clause runs; it builds the failure headers itself
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailureContext {
    pub data: JsonMap,
    pub call_id: Option<String>,
    pub model_id: Option<String>,
    pub version: Option<String>,
}

// The pipeline's error: the exception in the four shapes the handler tells apart, and the request it failed on
#[derive(Debug, thiserror::Error)]
#[error("{kind}")]
pub struct PassthroughFailure {
    pub kind: LlmApiFailure,
    pub context: Box<FailureContext>,
}

// B7324's exception mapper over _handle_llm_api_exception; the log line, the failure hook and the headers all happen there
pub struct PassthroughErrors {
    pub proxy_logging: Arc<ProxyLogging>,
    pub notices: Arc<BugReportNotices>,
    pub redactor: Redactor,
}

#[async_trait]
impl ExceptionMapper<UserAPIKeyAuth, PassthroughFailure> for PassthroughErrors {
    type Mapped = LlmApiAnswer;

    async fn handle_llm_api_exception(
        &self,
        error: PassthroughFailure,
        key: &UserAPIKeyAuth,
    ) -> LlmApiAnswer {
        let PassthroughFailure { kind, context } = error;
        let FailureContext {
            data,
            call_id,
            model_id,
            version,
        } = *context;
        let call = FailureCall {
            key,
            data,
            call_id: call_id.as_deref(),
            model_id: model_id.as_deref(),
            version: version.as_deref(),
            redactor: &self.redactor,
            notices: &self.notices,
            // get_custom_headers runs with no timing on the failure path
            timing: DetailedTiming::default(),
            logging: None,
        };
        handle_llm_api_exception(kind, call, &self.proxy_logging).await
    }
}

// ProxyModelNotFoundError is an HTTPException with an {"error": ...} detail
impl From<ProxyModelNotFoundError> for LlmApiFailure {
    fn from(not_found: ProxyModelNotFoundError) -> Self {
        let error = JsonValue::String(not_found.detail.error);
        let detail = JsonValue::Object(iter::once(("error".to_owned(), error)).collect());
        Self::from((ProxyModelNotFoundError::STATUS.as_u16(), detail))
    }
}

// What route_llm_request and litellm.allm_passthrough_route raise, in the shape _handle_llm_api_exception reads
impl From<LlmPassthroughError> for LlmApiFailure {
    fn from(error: LlmPassthroughError) -> Self {
        let message = error.to_string();
        let status = match error {
            LlmPassthroughError::Call(PassthroughCallError::UpstreamStatus {
                status,
                headers,
                body,
            }) => {
                return Self::Upstream {
                    status,
                    body,
                    headers: headers.into_iter().collect(),
                };
            }
            LlmPassthroughError::Call(PassthroughCallError::Mapped(provider)) => {
                return Self::Other(Box::new(PlainFailure::from(*provider)));
            }
            LlmPassthroughError::NotFound(not_found) => return Self::from(not_found),
            LlmPassthroughError::Blocked(_) => {
                return Self::from(Raised {
                    status: Some(ModelBlockedError::STATUS.as_u16()),
                    message: format!("litellm.PermissionDeniedError: {message}"),
                });
            }
            LlmPassthroughError::Call(PassthroughCallError::Routing { status, .. }) => Some(status),
            LlmPassthroughError::UserConfig(refusal) => return Self::from(refusal),
            // get_llm_provider's BadRequestError
            LlmPassthroughError::Call(
                PassthroughCallError::Resolution(_) | PassthroughCallError::MantleEndpoint(_),
            ) => Some(BAD_REQUEST),
            // a bare Exception and httpx's transport errors carry no status_code
            LlmPassthroughError::RouterMissing
            | LlmPassthroughError::Call(
                PassthroughCallError::ProviderNotFound(_) | PassthroughCallError::Transport(_),
            ) => None,
        };
        Self::from(Raised { status, message })
    }
}

// A refused user_config names the field the caller set; a Router(...) that raised while it built carries no status_code
impl From<UserConfigRefusal> for LlmApiFailure {
    fn from(refusal: UserConfigRefusal) -> Self {
        let message = refusal.to_string();
        let (status, param) = match refusal {
            UserConfigRefusal::Invalid { param, .. } => (Some(BAD_REQUEST), param),
            UserConfigRefusal::Build(_) => (None, None),
        };
        let mut plain = PlainFailure::from(Raised { status, message });
        plain.param = param;
        Self::Other(Box::new(plain))
    }
}

// The provider config's error class: its status_code, its message and the headers it was raised with
impl From<ProviderError> for PlainFailure {
    fn from(provider: ProviderError) -> Self {
        let mut plain = Self::from(Raised {
            status: Some(provider.status_code),
            message: provider.message,
        });
        plain.headers = provider.headers.unwrap_or_default().into_iter().collect();
        plain
    }
}

// What the pipeline itself can fail on, which LiteLLM would raise as a plain exception with no status
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("the request data could not be read as the pass-through call's arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error(transparent)]
    KeyFields(#[from] CustomHeadersError),
    #[error(transparent)]
    Gate(#[from] GateError),
    #[error(transparent)]
    Reply(#[from] ReplyError<PostCallHookError>),
    #[error(transparent)]
    Parts(#[from] PartsError),
}

impl From<PipelineError> for LlmApiFailure {
    fn from(error: PipelineError) -> Self {
        // a guardrail that blocks the reply keeps the exception it raised
        let raised = match error {
            PipelineError::Reply(
                ReplyError::Hook(hook)
                | ReplyError::EventStream(EventStreamError::Hook(PostCallHookError::Hook(hook))),
            ) => hook,
            other @ (PipelineError::Arguments(_)
            | PipelineError::KeyFields(_)
            | PipelineError::Gate(_)
            | PipelineError::Reply(_)
            | PipelineError::Parts(_)) => {
                let message = other.to_string();
                return Self::from(Raised {
                    status: None,
                    message,
                });
            }
        };
        Self::from(raised)
    }
}
