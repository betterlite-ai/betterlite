use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;

use super::RouterGeneric;
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::call_wrapper::state::LoggingHandle;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::ports::HookStamps;
use crate::router_completion::types::{Deployment, FallbackRun, RouterError};

// B310's update-before-fallbacks step and its retry-plus-fallback walk, carrying B10154's whole outcome so a bytes, stream or http answer survives the chain.
#[async_trait]
pub trait GenericFallbacks: Send + Sync {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError>;
    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError>;
}

// One attempt of the chain: the plain helper, or B312's messages attempt wrapping it.
#[async_trait]
pub trait GenericAttempt: Send + Sync {
    // A stream can resume after the initial walk has returned. Only the authenticated attempt can supply its caller.
    fn caller(&self) -> Option<Arc<UserAPIKeyAuth>> {
        None
    }

    // the request's logging object, which the fallback walk's cooldown reads
    fn logging(&self) -> Option<&LoggingHandle> {
        None
    }

    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError>;

    // LiteLLM's attempt shares its metadata dict with the fallback walk, so a failure hands the walk the hook's stamps
    async fn call_for_retry(&self, request: RequestMap) -> Result<AttemptSuccess, AttemptFailure> {
        Ok(AttemptSuccess {
            outcome: self.call(request).await?,
            stamps: HookStamps::default(),
        })
    }
}

// A stream can fail after opening, when its caller needs the selection for the recovery snapshot.
pub struct AttemptSuccess {
    pub outcome: GenericOutcome,
    pub stamps: HookStamps,
}

impl AttemptSuccess {
    pub(crate) fn with_stamps(
        answer: Result<GenericOutcome, GenericError>,
        stamps: HookStamps,
    ) -> Result<Self, AttemptFailure> {
        match answer {
            Ok(outcome) => Ok(Self { outcome, stamps }),
            Err(error) => Err(AttemptFailure { error, stamps }),
        }
    }
}

// a failed attempt and the pre-routing stamps its request held
#[derive(Debug)]
pub struct AttemptFailure {
    pub error: GenericError,
    pub stamps: HookStamps,
}

impl From<GenericError> for AttemptFailure {
    fn from(error: GenericError) -> Self {
        Self {
            error,
            stamps: HookStamps::default(),
        }
    }
}

// B303's _update_kwargs_with_deployment, whose metadata key, tool merge and timeout choice depend on the function name.
pub trait GenericDeployments: Send + Sync {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError>;
}

// B014's provider_for_generic_call: the provider a deployment's generic SDK call receives.
pub trait GenericProviders: Send + Sync {
    fn provider(&self, litellm_params: &JsonObject) -> Option<String>;
}

// B401's _add_deployment_model_to_endpoint_for_llm_passthrough_route: the chosen deployment's model inside a passthrough endpoint.
pub trait EndpointModels: Send + Sync {
    fn rewrite(
        &self,
        endpoint: &str,
        model: &str,
        model_name: &str,
        request: &RequestMap,
    ) -> String;
}

// B398's per_request_fallback_controls: the fallback and retry overrides every streaming attempt must see again.
pub trait FallbackControls: Send + Sync {
    fn controls(&self, request: &RequestMap) -> JsonObject;
}

// B399's _should_raise_anthropic_refusal_error: an Anthropic safeguard refusal re-enters the chain only when a content-policy fallback exists.
pub trait RefusalChecks: Send + Sync {
    fn raises(
        &self,
        function_name: &str,
        model: &str,
        response: &Json,
        request: &RequestMap,
    ) -> bool;
}

// The handle belongs to the whole request. Each provider attempt has its own stream lifetime.
pub struct MessagesLog {
    pub logging: LoggingHandle,
    pub superseded: Arc<AtomicBool>,
}

// A fallback can keep its primary alive until after the replacement stream closes.
#[derive(Default)]
pub struct ActiveStream(Mutex<Weak<AtomicBool>>);

impl ActiveStream {
    pub fn supersede(&self, next: Option<&Arc<AtomicBool>>) {
        let previous = mem::replace(
            &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner),
            next.map_or_else(Weak::new, Arc::downgrade),
        );
        if let Some(old) = previous.upgrade() {
            old.store(true, Ordering::Release);
        }
    }
}

// B982's anthropic_messages handler, composed to its final response or stream by the server adapter.
#[async_trait]
pub trait MessagesCall: Send + Sync {
    // Ports used only for unlogged calls must reject a requested binding before sending.
    fn bind_logging(&self, _log: MessagesLog) -> Result<Arc<dyn MessagesCall>, GenericError> {
        Err(GenericError::from(plain_error(
            "the messages call does not support request logging",
        )))
    }

    async fn call(
        &self,
        input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError>;
}

// The handler's answer with the source iterator FallbackAwareAnthropicMessagesStream reads through.
pub struct MessagesCallAnswer {
    pub answer: MessagesEntryResult,
    pub source: Arc<dyn MessagesStreamSource>,
}

// The source iterator's live readers; B982's chunk-only stream trait cannot report them itself, and a provider changes them as it advances.
pub trait MessagesStreamSource: Send + Sync {
    fn hidden_params(&self) -> HiddenParams;
    fn has_buffered_provider_output(&self) -> bool;
    fn chunks(&self) -> Option<Vec<Json>>;
    fn messages(&self) -> Option<Vec<Json>>;
    fn model(&self) -> Option<String>;
}

// B312's _ageneric_api_call_with_fallbacks_anthropic_messages_attempt: one attempt of the messages chain, wrapping a streaming answer for mid-stream fallback.
#[async_trait]
pub trait MessagesAttempt: Send + Sync {
    async fn attempt(
        &self,
        request: RequestMap,
        plain: Arc<dyn GenericAttempt>,
    ) -> Result<AttemptSuccess, AttemptFailure>;
}

// B312's _aanthropic_messages_with_streaming_fallbacks: the entry every anthropic_messages dispatch reaches.
#[async_trait]
pub trait MessagesEntry: Send + Sync {
    // An entry that can answer without calling the provider must invalidate the previous stream itself.
    fn bind_streams(&self, _active: Arc<ActiveStream>) -> Option<Arc<dyn MessagesEntry>> {
        None
    }

    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError>;
}

// The entry's arguments: the router it re-enters, the executor under original_generic_function, and the call type with the request kwargs.
pub struct MessagesEntryCall<'call> {
    pub router: &'call RouterGeneric,
    pub executor: Arc<dyn GenericCallExecutor>,
    pub request: GenericRequest,
}
