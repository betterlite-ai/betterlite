use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{
    GuardrailFailure, ModifyResponseFailure, SensitiveDataRouteFailure,
};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::{PreCallMarkers as _, PreCallToken};
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::live::LiveGuardrail;
use crate::failure_hook::lift::call_type_name;
use crate::guardrails::callback_caps::errors::{
    GuardrailGateError, ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::bridge::{metadata_buckets, write_buckets};

pub struct LiveCallback {
    pub live: Arc<LiveGuardrail>,
    pub base: Arc<GuardrailBase>,
    pub scoping: CallbackScoping,
    pub(super) token: PreCallToken,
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
        None
    }
    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        let fields = serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
            .map_err(|_error| GuardrailGateError::RequestedNotList)?;
        self.base
            .should_run_guardrail(
                &fields.0,
                GuardrailEventHooks::from(event),
                &BTreeSet::new(),
            )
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
        }
    }
    fn overrides(&self) -> HookOverrides {
        self.live.overrides()
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        !matches!(self.live.as_ref(), LiveGuardrail::Compression)
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        self.base.settings.switches.use_native_lifecycle_hooks
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }
    async fn pre_call(
        &self,
        _key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let mut fields = serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
            .map_err(invalid)?;
        let name = call_type_name(call_type).unwrap_or_default();
        let outcome = self.live.pre_call(&mut fields.0, &name).await;
        *data = convert(&fields)?;
        match outcome.map_err(proxy_error)? {
            PreCallOutcome::Unchanged => Ok(PreCallReturn::Unchanged),
            PreCallOutcome::Data(replacement) => Ok(PreCallReturn::Data(convert(&replacement)?)),
            PreCallOutcome::Text(text) => Ok(PreCallReturn::Text(text)),
            PreCallOutcome::Failure(error) => Err(proxy_error(*error)),
        }
    }
    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        _key: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        let mut fields = serde_json::from_value::<OpaqueParams>(JsonValue::Object(data.clone()))
            .map_err(invalid)?;
        let envelope = JsonMap::from_iter([("response".to_owned(), response)]);
        let mut body =
            serde_json::from_value::<OpaqueParams>(JsonValue::Object(envelope)).map_err(invalid)?;
        let outcome = self
            .live
            .post_call_success(&mut fields.0, body.0.get_mut("response"))
            .await;
        *data = convert(&fields)?;
        outcome
            .map_err(proxy_error)?
            .as_ref()
            .map(convert)
            .transpose()
    }
}

fn convert<T: Serialize, U: DeserializeOwned>(value: &T) -> Result<U, ProxyHookError> {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(invalid)
}

fn invalid(error: serde_json::Error) -> ProxyHookError {
    ProxyHookError::Http {
        status: 500,
        detail: error.to_string(),
    }
}

fn proxy_error(failure: GuardrailFailure) -> ProxyHookError {
    let message = failure.to_string();
    match failure {
        GuardrailFailure::Http { status, .. } | GuardrailFailure::HttpObject { status, .. } => {
            ProxyHookError::Http {
                status,
                detail: message,
            }
        }
        GuardrailFailure::GuardrailRaised {
            guardrail_name,
            status_code,
            blocked_content,
            ..
        } => ProxyHookError::GuardrailRaised {
            message,
            guardrail_name,
            status: status_code,
            blocked_content,
        },
        GuardrailFailure::BlockedPii {
            status_code,
            guardrail_name,
            ..
        } => ProxyHookError::GuardrailRaised {
            message,
            guardrail_name,
            status: status_code,
            blocked_content: true,
        },
        GuardrailFailure::SensitiveDataRoute(details) => route_error(*details),
        GuardrailFailure::ModifyResponse(details) => modified_error(*details),
        GuardrailFailure::Undeliverable(_) | GuardrailFailure::Other(_) => {
            ProxyHookError::Other(message)
        }
    }
}

fn route_error(details: SensitiveDataRouteFailure) -> ProxyHookError {
    let detection_info = match convert(&details.detection_info) {
        Ok(info) => info,
        Err(error) => return error,
    };
    ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
        session_id: details.session_id,
        route_to_model: details.route_to_model,
        guardrail_name: details.guardrail_name,
        sticky_session_routing: details.sticky_session_routing,
        detection_info,
    }))
}

fn modified_error(details: ModifyResponseFailure) -> ProxyHookError {
    let translated = convert(&(details.detection_info, details.original_response));
    let (detection_info, original_response) = match translated {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
        message: details.message,
        model: details.model,
        guardrail_name: details.guardrail_name,
        detection_info,
        original_response,
    }))
}
