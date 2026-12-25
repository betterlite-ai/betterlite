use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::passthrough_call::PassthroughCallError;
use betterlite_core::dispatch::llm_passthrough::error::{LlmPassthroughError, ModelBlockedError};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_passthrough::passthrough_processor::ExceptionMapper;
use serde_json::json;

use crate::api::llm_api_exception::convert::Raised;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, handle_llm_api_exception,
};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::proxy_logging::state::ProxyLogging;

// get_llm_provider's BadRequestError and the user_config refusal are 400s
const BAD_REQUEST: u16 = 400;

// What _handle_llm_api_exception reads off self.data when the route's except clause runs; it builds the failure headers itself
#[derive(Debug, Clone, Default, PartialEq)]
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
    proxy_logging: Arc<ProxyLogging>,
    notices: Arc<BugReportNotices>,
    redactor: Redactor,
}

impl PassthroughErrors {
    #[must_use]
    pub const fn new(
        proxy_logging: Arc<ProxyLogging>,
        notices: Arc<BugReportNotices>,
        redactor: Redactor,
    ) -> Self {
        Self {
            proxy_logging,
            notices,
            redactor,
        }
    }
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
        };
        handle_llm_api_exception(kind, call, &self.proxy_logging).await
    }
}

// What route_llm_request raises on the passthrough branches, in the shape _handle_llm_api_exception reads
impl From<LlmPassthroughError> for LlmApiFailure {
    fn from(error: LlmPassthroughError) -> Self {
        let message = error.to_string();
        let status = match error {
            LlmPassthroughError::Call(call) => return Self::from(call),
            // ProxyModelNotFoundError is an HTTPException with an {"error": ...} detail
            LlmPassthroughError::NotFound(not_found) => {
                let detail = json!({ "error": not_found.detail.error });
                return Self::from((ProxyModelNotFoundError::STATUS.as_u16(), detail));
            }
            LlmPassthroughError::Blocked(_) => {
                return Self::from(Raised {
                    status: Some(ModelBlockedError::STATUS.as_u16()),
                    message: format!("litellm.PermissionDeniedError: {message}"),
                });
            }
            LlmPassthroughError::UserConfig => Some(BAD_REQUEST),
            LlmPassthroughError::RouterMissing => None,
        };
        Self::from(Raised { status, message })
    }
}

// What litellm.allm_passthrough_route raises: httpx's status error, the provider's mapped exception or a plain one
impl From<PassthroughCallError> for LlmApiFailure {
    fn from(error: PassthroughCallError) -> Self {
        let message = error.to_string();
        let status = match error {
            PassthroughCallError::UpstreamStatus {
                status,
                headers,
                body,
            } => {
                return Self::Upstream {
                    status,
                    body,
                    headers: headers.into_iter().collect(),
                };
            }
            // the provider config's error class: its status_code, its message and the headers it was raised with
            PassthroughCallError::Mapped(provider) => {
                let ProviderError {
                    status_code,
                    message: text,
                    headers,
                    ..
                } = *provider;
                let mut plain = PlainFailure::from(Raised {
                    status: Some(status_code),
                    message: text,
                });
                plain.headers = headers.unwrap_or_default().into_iter().collect();
                return Self::Other(Box::new(plain));
            }
            PassthroughCallError::Routing { status, .. } => Some(status),
            PassthroughCallError::Resolution(_) | PassthroughCallError::MantleEndpoint(_) => {
                Some(BAD_REQUEST)
            }
            // a bare Exception and httpx's transport errors carry no status_code
            PassthroughCallError::ProviderNotFound(_) | PassthroughCallError::Transport(_) => None,
        };
        Self::from(Raised { status, message })
    }
}
