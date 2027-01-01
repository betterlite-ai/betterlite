pub mod timeout;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use self::timeout::TimeoutError;
use super::ports::CallCompaction;
use super::{CountKind, RouterCompletion};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::ChatStream;
use crate::call_wrapper::error::{CallError, CallErrorKind, plain_error};
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::call_wrapper::state::LoggingHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployment {
    pub model_name: String,
    pub litellm_params: JsonObject,
    pub model_info: JsonObject,
}

// RouterRateLimitError's type and cooldown_time, which the route reads back for the error type and the retry-after header.
#[derive(Debug, Clone, PartialEq)]
pub struct NoDeploymentFacts {
    pub error_type: String,
    pub cooldown_time: f64,
}

// num_retries is never replaced once B017's stamp set it; original is a MidStreamFallback envelope's original_exception.
#[derive(Debug, Clone, PartialEq, Error)]
#[error("{}", class_message(.class))]
pub struct RouterError {
    pub class: ErrorClass,
    pub kind: CallErrorKind,
    pub num_retries: Option<i64>,
    // boxed to keep the error under result_large_err's 128-byte limit
    pub timeout: Option<Box<Json>>,
    #[source]
    pub routing_timeout: Option<Box<TimeoutError>>,
    pub failed_deployment_id: Option<String>,
    pub original: Option<Box<ErrorClass>>,
    // boxed like timeout, for result_large_err's 128-byte limit
    pub no_deployment: Option<Box<NoDeploymentFacts>>,
    // the provider's headers the failed call answered with, boxed for the same limit
    pub response_headers: Option<Box<ResponseHeaders>>,
    // the openai SDK's e.body of a provider answer, boxed for the same limit
    pub sent_body: Option<Box<Json>>,
    // the polyfill error an attempt raised, which the fallback walk hands back as it was raised
    pub context: Option<Box<ContextManagementError>>,
}

impl From<CallError> for RouterError {
    fn from(error: CallError) -> Self {
        Self {
            class: error.class,
            kind: error.kind,
            num_retries: error.num_retries,
            timeout: error.timeout,
            routing_timeout: None,
            failed_deployment_id: None,
            original: None,
            no_deployment: None,
            response_headers: error.response_headers,
            sent_body: error.sent_body,
            context: None,
        }
    }
}

impl From<serde_json::Error> for RouterError {
    fn from(error: serde_json::Error) -> Self {
        Self::from(plain_error(&error.to_string()))
    }
}

impl From<&str> for RouterError {
    fn from(text: &str) -> Self {
        Self::from(plain_error(text))
    }
}

impl From<String> for RouterError {
    fn from(text: String) -> Self {
        Self::from(plain_error(&text))
    }
}

impl From<ErrorClass> for RouterError {
    fn from(class: ErrorClass) -> Self {
        Self::from(CallError::from(class))
    }
}

pub enum AsyncAnswer {
    Response(Box<Json>),
    Stream(Box<dyn RouterStream>),
}

pub enum SyncAnswer {
    Response(Box<Json>),
    Stream(Box<dyn SyncChunkStream>),
}

#[async_trait]
pub trait RouterStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError>;
    async fn close(&mut self);
    fn hidden_params(&self) -> JsonObject;
}

pub trait SyncChunkStream: Send {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>>;
    fn close(&mut self);
    fn hidden_params(&self) -> JsonObject;
    // _base_hidden_params: set only when a fallback stream's hidden params are adopted.
    fn base_hidden_params(&self) -> Option<JsonObject> {
        None
    }
    fn model(&self) -> &str;
    fn provider(&self) -> Option<&str>;
}

// A retry may exclude a deployment even when the exception has no cooldown stamp.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct RetryFailure {
    #[source]
    pub error: Box<RouterError>,
    pub retry_skip_deployment_id: Option<String>,
    // the pre-routing pick the attempt stamped into its metadata, a dict Python's attempt shares with the fallback walk
    pub pre_routing_selection: Option<String>,
}

impl From<RouterError> for RetryFailure {
    fn from(error: RouterError) -> Self {
        Self {
            error: Box::new(error),
            retry_skip_deployment_id: None,
            pre_routing_selection: None,
        }
    }
}

impl From<RetryFailure> for RouterError {
    fn from(failure: RetryFailure) -> Self {
        *failure.error
    }
}

#[async_trait]
pub trait AsyncAttempt: Send + Sync {
    // The attempt owns the request scope across retries and stream takeovers.
    fn logging(&self) -> Option<&LoggingHandle> {
        None
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError>;

    async fn call_for_retry(&self, request: RequestMap) -> Result<AsyncAnswer, RetryFailure> {
        self.call(request).await.map_err(RetryFailure::from)
    }

    // An adapter that disables inner fallbacks needs the outer router to apply target overrides.
    fn delegate_nested_fallbacks(&self) -> bool {
        false
    }
}

#[async_trait]
pub trait SyncAttempt: Send + Sync {
    fn logging(&self) -> Option<&LoggingHandle> {
        None
    }

    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError>;
}

// BlockingBridge::block_on is not dyn-safe, and the sync stream drives the async fallback executor from outside a runtime.
pub trait SyncBridge: Send + Sync {
    fn block_on(
        &self,
        future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError>;
}

pub trait DeploymentSlot: Send {
    fn release(self: Box<Self>);
}

// Router.async_get_available_deployment's inputs, plus the compaction handle only the async attempt passes
pub struct Selection<'request>(
    pub &'request str,
    pub &'request Json,
    pub Option<&'request str>,
    pub &'request RequestMap,
    pub Option<&'request UserAPIKeyAuth>,
    pub Option<&'request dyn CallCompaction>,
);

// A pick and the request keys the route assigned or dropped while it picked, which Python's filters and pre-routing hook make in place on request_kwargs.
pub struct Picked {
    pub deployment: Deployment,
    pub edits: RequestMap,
    // the keys the tier pins and the ceiling restore took off the request, which an edit of the same key puts back
    pub removed: Vec<String>,
}

impl Picked {
    // Completion callers lend the request's own messages list; the others lend a made-up turn or the embedding input, with no thinking block to strip.
    pub fn apply(self, request: &mut RequestMap, messages: &mut Json) -> Deployment {
        if let Some(edited) = self.edits.get("messages") {
            messages.clone_from(edited);
        }
        for key in &self.removed {
            drop(request.shift_remove(key));
        }
        request.extend(self.edits);
        self.deployment
    }
}

// litellm_logging_obj and the authenticated key: every attempt of one router call gets the ones the call was handed
#[derive(Clone, Default)]
pub struct AttemptScope {
    pub logging: Option<LoggingHandle>,
    pub caller: Option<Arc<UserAPIKeyAuth>>,
}

// The two calls _prompt_management_factory ends in, over the RouterCompletion that runs the factory.
pub struct PromptCalls<'router>(pub &'router RouterCompletion, pub &'router AttemptScope);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterService {
    ACompletion,
    AsyncGetAvailableDeployment,
}

pub struct StreamTakeover {
    pub stream: ChatStream,
    pub messages: Json,
    pub model: String,
    pub provider: Option<String>,
    pub hidden: JsonObject,
    pub slot: Option<Box<dyn DeploymentSlot>>,
    pub run: FallbackRun,
    pub attempt: Arc<dyn AsyncAttempt>,
}

#[derive(Debug, Clone)]
pub struct FallbackRun {
    pub request: RequestMap,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
    pub include_fallback_errors: bool,
    // the key authentication resolved for the call, which every hop's access and budget checks decide on
    pub caller: Option<Arc<UserAPIKeyAuth>>,
}

// Router.fallbacks and context_window_fallbacks as update_settings left them, None where no runtime value replaced the startup one
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouterChains {
    pub fallbacks: Option<Json>,
    pub context_window_fallbacks: Option<Json>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallCounts {
    pub total: u64,
    pub success: u64,
    pub fail: u64,
}

impl CallCounts {
    pub(crate) const fn bump(&mut self, kind: CountKind) {
        let counter = match kind {
            CountKind::Total => &mut self.total,
            CountKind::Success => &mut self.success,
            CountKind::Fail => &mut self.fail,
        };
        *counter = counter.saturating_add(1);
    }
}

// The fallback stream's hidden params and the header map they carry, prepared once per adoption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedHidden {
    pub hidden: JsonObject,
    pub headers: AdditionalHeaders,
}
