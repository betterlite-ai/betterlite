use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;

use super::errors::{GuardrailGateError, HttpException, ProxyHookError};
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestHooks {
    pub pre_call: bool,
    pub moderation: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostCallHooks {
    pub success: bool,
    pub failure: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeaderHooks {
    pub response_headers: bool,
    pub accepts_call_info: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamingHooks {
    pub chunk: bool,
    pub iterator: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookOverrides {
    pub apply_guardrail: bool,
    pub filter_listed_models: bool,
    pub request: RequestHooks,
    pub post_call: PostCallHooks,
    pub headers: HeaderHooks,
    pub streaming: StreamingHooks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreCallReturn {
    Unchanged,
    Data(JsonMap),
    Text(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallInfo {
    pub custom_llm_provider: Option<String>,
    pub model_info: Option<JsonMap>,
    pub api_base: Option<String>,
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeadersContext<'request> {
    pub request_headers: Option<&'request BTreeMap<String, String>>,
    pub call_info: Option<&'request CallInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureReply {
    Original,
    Replace(HttpException),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardrailEvent {
    PreCall,
    PostCall,
    DuringCall,
    LoggingOnly,
    PreMcpCall,
    DuringMcpCall,
    PostMcpCall,
    RealtimeInputTranscription,
}

#[async_trait]
pub trait ProxyCallback: Send + Sync {
    fn overrides(&self) -> HookOverrides;
    fn class_name(&self) -> &str;
    fn is_base_logger(&self) -> bool;
    fn enforces_request_content(&self) -> bool;
    fn use_native_lifecycle_hooks(&self) -> bool;
    fn guardrail(&self) -> Option<&dyn GuardrailCallback>;

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        Ok(PreCallReturn::Unchanged)
    }

    async fn moderation(
        &self,
        _data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        _call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        Ok(())
    }

    async fn post_call_success(
        &self,
        _data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        _response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }

    async fn post_call_failure(
        &self,
        _request_data: &mut JsonMap,
        _original_exception: &ProxyHookError,
        _user_api_key_dict: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        Ok(FailureReply::Original)
    }

    async fn response_headers(
        &self,
        _data: &JsonMap,
        _user_api_key_dict: &UserAPIKeyAuth,
        _response: &JsonValue,
        _context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        Ok(BTreeMap::new())
    }

    async fn streaming_chunk(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _response: &str,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }

    async fn filter_listed_models(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        Ok(model_names)
    }

    // CustomLogger's async_post_call_streaming_iterator_hook yields every item it gets
    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        _call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        pass_through(source)
    }

    // CustomGuardrail's apply_guardrail answers the inputs unchanged
    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(async move { Ok(inputs) })
    }
}

// Every upstream item goes on as it came, and an upstream error stays the same error
#[must_use]
pub fn pass_through(source: ItemStream<'_>) -> HookStream<'_> {
    Box::pin(source.map(|item| {
        item.map(StreamOutput::Item)
            .map_err(|failure| StreamHookError::Loop(StreamLoopError::Source { source: failure }))
    }))
}

pub trait GuardrailCallback: Send + Sync {
    fn guardrail_name(&self) -> Option<&str>;
    fn run_in_parallel(&self) -> bool;
    fn scan_raw_request(&self) -> bool;
    fn use_native_during_call_hook(&self) -> bool;
    fn event_hook_is_set(&self) -> bool;
    fn moderation_check(&self) -> Option<&str>;
    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError>;
    fn mark_pre_call_hook_ran(&self, data: &mut JsonMap);
    fn skip_flags(&self) -> GuardrailSkipFlags {
        GuardrailSkipFlags::default()
    }
    // the CustomGuardrail attribute that keeps an Override iterator from being translated
    fn mask_response_content(&self) -> bool {
        false
    }
    // the CustomGuardrail settings a pipeline step and the invocation record read
    fn base(&self) -> Option<Arc<GuardrailBase>> {
        None
    }
    // B8666's held class, which answers the pipeline step's facts and runs its hooks
    fn as_live(&self) -> Option<&LiveCallback> {
        None
    }
    // the CustomGuardrail streaming_* attributes the unified hook reads
    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::new()
    }
}

pub trait ProxyCallbackSource: Send + Sync {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>>;
}
