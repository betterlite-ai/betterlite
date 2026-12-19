use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;

use super::wrap::{WrapInput, guarded_items};
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::chunk::StreamingChunkCall;
use crate::guardrails::proxy_stream_wrapper::serve_log::{ParkedStreamLogging, fire};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::state::route_hooks::{post_call_failure_hook, post_call_streaming_hook};
use crate::proxy_logging::state::{FailureCall, ProxyLogging};
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, ItemStream, StreamFailure, StreamHooks,
};
use crate::stream_chunks::StreamItem;

// ProxyLogging's streaming hooks for one stream, over the callbacks listed when the stream started
pub struct ProxyStreamHooks {
    pub logging: Arc<ProxyLogging>,
    pub capabilities: Arc<CallbackCapabilities>,
    // the request's parked stream logging, which the guardrail wrapper and the deferred fire share
    pub parking: Option<Arc<RequestParking>>,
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
            .map_err(|error| hook_failure(&error))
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
        let raised = raised_error(failure);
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

// What post_call_failure_hook gets as original_exception: the failure's message, type, param and status code
fn raised_error(failure: &StreamFailure) -> ProxyHookError {
    let code = match failure.status_code {
        Some(status) => ExceptionCode::Status(i64::from(status)),
        None => ExceptionCode::Absent,
    };
    let param = match &failure.param {
        FailureParam::Text(text) => Some(text.clone()),
        FailureParam::Missing | FailureParam::Null => None,
    };
    let error_type = match &failure.error_type {
        FailureType::Text(text) => text.clone(),
        FailureType::Missing | FailureType::Null => String::from("None"),
    };
    let init = ProxyExceptionInit {
        message: failure.message.clone(),
        error_type,
        param,
        code,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    };
    ProxyHookError::from(ProxyException::new(init))
}

// The generator's except branch: an HTTPException is raised again, anything else keeps what getattr reads off it
pub(super) fn hook_failure(error: &ProxyHookError) -> StreamFailure {
    let (status_code, kind) = match error {
        ProxyHookError::Http { status, .. } => (Some(*status), FailureKind::Http),
        ProxyHookError::GuardrailRaised { status, .. } => (Some(*status), FailureKind::Other),
        ProxyHookError::Proxy(exception) => (exception.code.parse().ok(), FailureKind::Other),
        ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => (None, FailureKind::Other),
    };
    let (error_type, param) = match error {
        ProxyHookError::Proxy(exception) => (
            FailureType::Text(exception.error_type.clone()),
            exception
                .param
                .clone()
                .map_or(FailureParam::Null, FailureParam::Text),
        ),
        ProxyHookError::Http { .. }
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => (FailureType::Missing, FailureParam::Missing),
    };
    StreamFailure {
        message: error.to_string(),
        error_type,
        param,
        status_code,
        code: None,
        body: None,
        kind,
    }
}
