use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrail_dispatch::ports::CallerToolCalls as _;

use super::wrap::{WrapInput, guarded_items};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::chunk::StreamingChunkCall;
use crate::guardrails::proxy_stream_wrapper::serve_log::{ParkedStreamLogging, fire};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::state::route_hooks::{post_call_failure_hook, post_call_streaming_hook};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure, StreamHooks,
};
use crate::stream_chunks::StreamItem;

// ProxyLogging's streaming hooks for one stream, over the callbacks listed when the stream started
pub struct ProxyStreamHooks {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) capabilities: Arc<CallbackCapabilities>,
    // the request's parked stream logging, which the guardrail wrapper and the deferred fire share
    pub(super) parking: Option<Arc<RequestParking>>,
    // a chunk hook error ends the stream, so the failure hook gets that exception and not a rebuilt one
    pub(super) raised: Mutex<Option<ProxyHookError>>,
    // the one tool-call store; a wrapped stream reads the view of the key it serves
    pub(super) tool_calls: CallerToolCallStore,
}

#[async_trait]
impl StreamHooks<UserAPIKeyAuth> for ProxyStreamHooks {
    fn needs_iterator_wrap(&self) -> bool {
        self.capabilities.streaming.has_iterator_override
    }

    fn needs_per_chunk_hook(&self) -> bool {
        self.capabilities.needs_per_chunk_hook
    }

    fn wrap_iterator(
        &self,
        items: ItemStream,
        key: &UserAPIKeyAuth,
        request_data: &JsonObject,
    ) -> ItemStream {
        let input = WrapInput {
            logging: Arc::clone(&self.logging),
            parking: self.parking.as_ref().map(Arc::clone),
            key: key.clone(),
            tool_calls: self.tool_calls.for_key(Some(key)),
            request_data: request_data.clone(),
        };
        guarded_items(input, items)
    }

    async fn chunk_hook(
        &self,
        item: StreamItem,
        key: &UserAPIKeyAuth,
        request_data: &JsonObject,
        str_so_far: Option<&str>,
    ) -> Result<StreamItem, StreamFailure> {
        let data: JsonMap = convert(request_data).map_err(|error| hook_failure(&error))?;
        let call = StreamingChunkCall {
            data: &data,
            response: item,
            user_api_key_dict: key,
            str_so_far,
        };
        post_call_streaming_hook(&self.logging, call)
            .await
            .map_err(|error| self.raising(error))
    }

    // LiteLLM's generator awaits post_call_failure_hook and drops what it answers
    async fn failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        failure: &StreamFailure,
        request_data: &JsonObject,
    ) -> Result<(), StreamFailure> {
        // the hook pops litellm_logging_obj and standard_logging_object, so it gets a copy of the map
        let mut data: JsonMap = convert(request_data).map_err(|error| hook_failure(&error))?;
        let raised = self.raised_error(failure);
        let failure_call = FailureCall {
            request_data: &mut data,
            error: &raised,
            auth: key,
            key: FailureKey {
                request_route: None,
                team_id: None,
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: None,
            traceback: None,
            logging: None,
        };
        let _replacement = post_call_failure_hook(&self.logging, failure_call).await;
        Ok(())
    }

    fn fire_deferred_stream_logging(&self, _request_data: &JsonObject) {
        fire(
            self.parking
                .as_deref()
                .map(|parking| -> &dyn ParkedStreamLogging { parking }),
        );
    }
}

impl ProxyStreamHooks {
    fn raising(&self, error: ProxyHookError) -> StreamFailure {
        let failure = hook_failure(&error);
        *self.raised.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        failure
    }

    // post_call_failure_hook's original_exception: the chunk hook's own error, else the class the failure names
    fn raised_error(&self, failure: &StreamFailure) -> ProxyHookError {
        let stashed = self
            .raised
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(error) = stashed {
            return error;
        }
        match failure.kind {
            FailureKind::Http => ProxyHookError::Http {
                status: failure.status_code.unwrap_or(500),
                detail: failure.message.clone(),
            },
            FailureKind::Other => ProxyHookError::Other(failure.message.clone()),
        }
    }
}

// The generator's except branch: an HTTPException is raised again, anything else keeps what getattr reads off it
pub(super) fn hook_failure(error: &ProxyHookError) -> StreamFailure {
    let status_code = match error {
        ProxyHookError::Http { status, .. }
        | ProxyHookError::GuardrailRaised { status, .. }
        | ProxyHookError::Provider { status, .. } => Some(*status),
        ProxyHookError::Proxy(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => None,
    };
    let mut failure = StreamFailure {
        message: error.to_string(),
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code,
        code: None,
        body: None,
        kind: FailureKind::Other,
    };
    match error {
        ProxyHookError::Http { .. } => failure.kind = FailureKind::Http,
        ProxyHookError::Proxy(exception) => {
            // a ProxyException has no status_code, so getattr's 500 default stands
            failure.error_type = FailureType::Text(exception.error_type.clone());
            failure.param = exception
                .param
                .clone()
                .map_or(FailureParam::Null, FailureParam::Text);
        }
        ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => {}
    }
    failure
}
