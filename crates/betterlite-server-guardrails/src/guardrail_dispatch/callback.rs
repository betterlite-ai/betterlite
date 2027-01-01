mod stream_bridge;
mod streaming;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::{PreCallMarkers as _, PreCallToken};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;

use super::hook_errors::{convert, invalid, proxy_error};
use super::live::LiveGuardrail;
use super::ports::StreamParts;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, GuardrailEvent, HeadersContext, HookOverrides, PreCallReturn,
    ProxyCallback,
};
use crate::guardrails::hook_execution::bridge::{metadata_buckets, write_buckets};
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

// a clone shares every Arc, so the pipeline can own the held class the callback list holds
#[derive(Clone)]
pub struct LiveCallback {
    pub live: Arc<LiveGuardrail>,
    pub base: Arc<GuardrailBase>,
    pub token: PreCallToken,
    pub scoping: CallbackScoping,
    pub stream_parts: Arc<StreamParts>,
    pub clock: Arc<dyn InvocationClock>,
}

impl LiveCallback {
    #[must_use]
    pub(super) const fn scoping_flags(&self) -> GuardrailSkipFlags {
        GuardrailSkipFlags {
            skip_system_message: self.scoping.skip_system_message,
            skip_tool_message: self.scoping.skip_tool_message,
            scan_only_tool_results: self.scoping.scan_only_tool_results,
        }
    }
}

impl From<GuardrailEvent> for GuardrailEventHooks {
    fn from(event: GuardrailEvent) -> Self {
        match event {
            GuardrailEvent::PreCall => Self::PreCall,
            GuardrailEvent::PostCall => Self::PostCall,
            GuardrailEvent::DuringCall => Self::DuringCall,
            GuardrailEvent::LoggingOnly => Self::LoggingOnly,
            GuardrailEvent::PreMcpCall => Self::PreMcpCall,
            GuardrailEvent::DuringMcpCall => Self::DuringMcpCall,
            GuardrailEvent::PostMcpCall => Self::PostMcpCall,
            GuardrailEvent::RealtimeInputTranscription => Self::RealtimeInputTranscription,
        }
    }
}

impl GuardrailCallback for LiveCallback {
    fn guardrail_name(&self) -> Option<&str> {
        self.base.settings.guardrail_name.as_deref()
    }
    fn run_in_parallel(&self) -> bool {
        self.base.settings.run_in_parallel
    }
    fn scan_raw_request(&self) -> bool {
        self.base.settings.scan_raw_request
    }
    fn use_native_during_call_hook(&self) -> bool {
        self.base.settings.switches.use_native_during_call_hook
    }
    fn event_hook_is_set(&self) -> bool {
        self.base.settings.event_hook.is_some()
    }
    fn moderation_check(&self) -> Option<&str> {
        match self.live.as_ref() {
            LiveGuardrail::Vendor(hook) => hook.moderation_check(),
            LiveGuardrail::ToolPermission(_)
            | LiveGuardrail::ToolPolicy(_)
            | LiveGuardrail::Presidio(_)
            | LiveGuardrail::SemanticGuard(_)
            | LiveGuardrail::Compression
            | LiveGuardrail::VigilGuard(_)
            | LiveGuardrail::Xecguard(_)
            | LiveGuardrail::Typesafe(_) => None,
        }
    }
    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        let fields = serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
            .map_err(|_error| GuardrailGateError::RequestedNotList)?;
        self.live
            .should_run_guardrail(&self.base, &fields.0, GuardrailEventHooks::from(event))
            .map_err(|error| match error {
                GuardrailSelectionError::TagMode { .. } => GuardrailGateError::TagMode,
                GuardrailSelectionError::RequestedNotList
                | GuardrailSelectionError::DynamicParamsNotObject { .. } => {
                    GuardrailGateError::RequestedNotList
                }
            })
    }
    fn mark_pre_call_hook_ran(&self, data: &mut JsonMap) {
        let marked = metadata_buckets(data).and_then(|mut buckets| {
            self.base.mark_pre_call_hook_ran(&self.token, &mut buckets);
            write_buckets(data, &buckets)
        });
        if marked.is_err() {
            tracing::error!("failed to record pre-call guardrail marker");
        }
    }
    fn skip_flags(&self) -> GuardrailSkipFlags {
        self.scoping_flags()
    }
    fn mask_response_content(&self) -> bool {
        self.base.settings.mask_response_content
    }
    fn base(&self) -> Option<Arc<GuardrailBase>> {
        Some(Arc::clone(&self.base))
    }
    fn as_live(&self) -> Option<&Self> {
        Some(self)
    }
    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        streaming::streaming_attributes(self.live.as_ref())
    }
}

#[async_trait]
impl ProxyCallback for LiveCallback {
    fn class_name(&self) -> &str {
        match self.live.as_ref() {
            LiveGuardrail::ToolPermission(_) => "ToolPermissionGuardrail",
            LiveGuardrail::ToolPolicy(_) => "ToolPolicyGuardrail",
            LiveGuardrail::Presidio(_) => "_OPTIONAL_PresidioPIIMasking",
            LiveGuardrail::SemanticGuard(_) => "SemanticGuardrail",
            LiveGuardrail::Compression => "Compression",
            LiveGuardrail::VigilGuard(_) => "VigilGuardGuardrail",
            LiveGuardrail::Xecguard(_) => "XecGuardGuardrail",
            LiveGuardrail::Typesafe(_) => "TypeSafeGuardrail",
            LiveGuardrail::Vendor(hook) => hook.class_name(),
        }
    }
    fn overrides(&self) -> HookOverrides {
        self.live.overrides()
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        self.base.settings.switches.use_native_lifecycle_hooks
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }
    async fn pre_call(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let mut fields = read_fields(data)?;
        let outcome = self
            .live
            .pre_call(key, &mut fields.0, call_type.name())
            .await;
        write_fields(&fields, data)?;
        match outcome.map_err(|failure| proxy_error(&failure))? {
            PreCallOutcome::Unchanged => Ok(PreCallReturn::Unchanged),
            PreCallOutcome::Data(replacement) => Ok(PreCallReturn::Data(convert(&replacement)?)),
            PreCallOutcome::Text(text) => Ok(PreCallReturn::Text(text)),
            PreCallOutcome::Failure(error) => Err(proxy_error(&error)),
        }
    }
    async fn moderation(
        &self,
        data: &mut JsonMap,
        user_api_key_dict: Option<&UserAPIKeyAuth>,
        call_type: HookCallType,
    ) -> Result<(), ProxyHookError> {
        let mut fields = read_fields(data)?;
        let outcome = self
            .live
            .moderation(user_api_key_dict, &mut fields.0, call_type.name())
            .await;
        write_fields(&fields, data)?;
        if let Err(failure) = outcome {
            return Err(proxy_error(&failure));
        }
        Ok(())
    }
    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        key: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let mut fields = read_fields(data)?;
        let envelope = JsonMap::from_iter([("response".to_owned(), response)]);
        let mut body: OpaqueParams = convert(&JsonValue::Object(envelope))?;
        let outcome = self
            .live
            .post_call_success(key, &mut fields.0, body.0.get_mut("response"))
            .await;
        write_fields(&fields, data)?;
        outcome
            .map_err(|failure| proxy_error(&failure))?
            .as_ref()
            .map(convert)
            .transpose()
    }
    async fn post_call_failure(
        &self,
        data: &mut JsonMap,
        original: &ProxyHookError,
        _user_api_key_dict: &UserAPIKeyAuth,
        traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        let mut fields = read_fields(data)?;
        let outcome = self
            .live
            .post_call_failure(&mut fields.0, original, traceback);
        write_fields(&fields, data)?;
        Ok(outcome.map_or(FailureReply::Original, FailureReply::Replace))
    }
    async fn response_headers(
        &self,
        data: &JsonMap,
        _user_api_key_dict: &UserAPIKeyAuth,
        response: &JsonValue,
        _context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        let fields = read_fields(data)?;
        let body: GuardrailValue = convert(response)?;
        Ok(self.live.response_headers(&fields.0, &body))
    }
    async fn streaming_chunk(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        response: &str,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let chunk = self.live.streaming_chunk(user_api_key_dict, response).await;
        Ok(chunk
            .map_err(|failure| proxy_error(&failure))?
            .map(JsonValue::String))
    }
    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        stream_bridge::iterator_hook(self, source, call)
    }
    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(self.live.apply_guardrail(inputs, data, input_type, None))
    }
}

fn read_fields(data: &JsonMap) -> Result<OpaqueParams, ProxyHookError> {
    serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
        .map_err(|error| invalid(&error))
}

fn write_fields(fields: &OpaqueParams, data: &mut JsonMap) -> Result<(), ProxyHookError> {
    *data = convert(fields)?;
    Ok(())
}
