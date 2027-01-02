use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::rate_limit_usage::TokenRateLimitType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::model_descriptors::ModelDescriptorBuilder;
use betterlite_rate_limit::post_call_settlement::failure_event::FailureEvent;
use betterlite_rate_limit::post_call_settlement::success_event::SuccessCallback;
use betterlite_rate_limit::reconciliation_operations::io_token::{
    IoTokenReconciliation, IoTokenResponse,
};
use betterlite_rate_limit::reconciliation_operations::scope_targets::ScopeMetadata;
use betterlite_rate_limit::reconciliation_operations::success_event::SuccessEvent;
use betterlite_rate_limit::reconciliation_operations::success_event::SuccessResponse;
use betterlite_rate_limit::usage_resolution::{ResponseObject, Usage};
use indexmap::IndexMap;

use crate::proxy_logging::adapters::limiter::convert::{
    decision_usage, response_usage, usage_from_value,
};
use crate::proxy_logging::adapters::limiter::shared::{CLASS_NAME, HookShared, SharedModelGroups};

#[must_use]
pub fn logger_identity(phase: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: CLASS_NAME.to_owned(),
        attributes: IndexMap::from([("phase".to_owned(), Attribute::Text(phase.to_owned()))]),
    }
}

// _PROXY_MaxParallelRequestsHandler_v3.async_log_success_event
pub struct V3SuccessLogger {
    pub shared: Arc<HookShared>,
}

pub(super) struct SuccessUsage {
    call_id: Option<String>,
    user: Option<String>,
    model: Option<String>,
    metadata: MetadataMap,
    scope: ScopeMetadata,
    combined_usage: Option<Usage>,
    response: Option<Usage>,
}

impl SuccessUsage {
    fn from_event(event: &LoggerEvent, shared: &HookShared) -> Option<Self> {
        let payload = &event.payload;
        let mut usage = if shared.inline_success.load(Ordering::Acquire) {
            // Non-streaming successes already settle in the post-call hook.
            if !event.stream {
                return None;
            }
            let id = payload.litellm_call_id.as_ref()?;
            let mut entries = shared
                .stashes
                .entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *entries.get_mut(id)?.stream.take()?
        } else {
            let metadata = merged_metadata(event);
            Self {
                call_id: payload.litellm_call_id.clone(),
                user: payload.end_user.clone(),
                model: payload.model_group.clone(),
                scope: scope_metadata(payload, &metadata),
                metadata,
                combined_usage: None,
                response: None,
            }
        };
        usage.response = response_usage(payload.response.as_ref());
        if let Some(combined) = decision_usage(payload.metadata.usage_object.as_ref()) {
            usage.combined_usage = Some(combined);
        }
        Some(usage)
    }

    pub(super) fn from_hook(
        data: &JsonMap,
        auth: Option<&UserAPIKeyAuth>,
        response: &JsonValue,
    ) -> Self {
        let metadata = data
            .get("litellm_metadata")
            .filter(|value| value.is_object())
            .or_else(|| data.get("metadata"))
            .and_then(|value| serde_json::from_value::<MetadataMap>(value.clone()).ok())
            .unwrap_or_default();
        let account = auth.map(account_limits).unwrap_or_default();
        let scope = ScopeMetadata {
            user_api_key_hash: account.hashed_api_key.map(str::to_owned),
            user_api_key_user_id: auth
                .and_then(|key| key_identity(key).user_id)
                .map(str::to_owned),
            user_api_key_team_id: account.team_id.map(str::to_owned),
            user_api_key_org_id: account.org_id.map(str::to_owned),
            user_api_key_project_id: account.project_id.map(str::to_owned),
            user_api_key_end_user_id: auth.and_then(|key| token_view(key).end_user_id),
            agent_id: metadata_text(&metadata, "agent_id"),
            session_id: metadata_text(&metadata, "session_id"),
            trace_id: metadata_text(&metadata, "trace_id"),
        };
        let text = |field: &str| {
            data.get(field)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Self {
            call_id: text("litellm_call_id"),
            user: text("user"),
            model: text("model"),
            metadata,
            scope,
            combined_usage: data
                .get("combined_usage_object")
                .cloned()
                .and_then(usage_from_value),
            response: response.get("usage").cloned().and_then(usage_from_value),
        }
    }

    pub(super) async fn settle(self, shared: &HookShared, stream: bool) {
        let call_id = self.call_id.as_deref();
        let slot = shared.stashes.slot(call_id);
        let response_object = self.response.map(ResponseObject::Mapping);
        let fallback = ResponseObject::Mapping(Usage::default());
        let io_response = response_object.as_ref().unwrap_or(&fallback);
        let models = model_descriptors(shared);
        let success_event = SuccessEvent {
            response: response_object
                .as_ref()
                .map_or(SuccessResponse::Unmodelled, SuccessResponse::Modelled),
            combined_usage: self.combined_usage.as_ref(),
            rate_limit_type: TokenRateLimitType::Total,
            logging: &self.scope,
            request_metadata: &self.metadata,
            request_user: self.user.as_deref(),
            model_group: self.model.as_deref(),
            stash: &slot,
            call_id,
            models: &models,
            window_size: shared.window_size,
        };
        let callback = SuccessCallback {
            event: success_event,
            io: IoTokenReconciliation {
                response: IoTokenResponse::Response(io_response),
                combined_usage: self.combined_usage.as_ref(),
                window_size: shared.window_size,
            },
        };
        shared.settlement().log_success_event(&callback).await;
        if stream {
            let _retired = shared.stashes.remove(call_id);
        } else {
            shared.stashes.finish_success(call_id, false);
        }
    }
}

fn model_descriptors(shared: &HookShared) -> ModelDescriptorBuilder {
    ModelDescriptorBuilder {
        window_size: shared.window_size,
        resolver: Box::new(SharedModelGroups(Arc::clone(&shared.limiter.model_groups))),
    }
}

#[async_trait]
impl CallbackLogger for V3SuccessLogger {
    fn callback_name(&self) -> &str {
        CLASS_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(usage) = SuccessUsage::from_event(&event, &self.shared) {
            usage.settle(&self.shared, event.stream).await;
        }
        Ok(())
    }
}

// _PROXY_MaxParallelRequestsHandler_v3.async_log_failure_event
pub struct V3FailureLogger {
    pub shared: Arc<HookShared>,
}

impl V3FailureLogger {
    async fn log_failure(&self, event: &LoggerEvent) {
        let payload = &event.payload;
        let call_id = payload.litellm_call_id.as_deref();
        let slot = self.shared.stashes.remove(call_id);
        let combined_usage = decision_usage(payload.metadata.usage_object.as_ref());
        let failure_event = FailureEvent {
            stash: &slot,
            call_id,
            combined_usage: combined_usage.as_ref(),
            rate_limit_type: TokenRateLimitType::Total,
            window_size: self.shared.window_size,
        };
        self.shared
            .settlement()
            .log_failure_event(&failure_event)
            .await;
    }
}

#[async_trait]
impl CallbackLogger for V3FailureLogger {
    fn callback_name(&self) -> &str {
        CLASS_NAME
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.log_failure(&event).await;
        Ok(())
    }
}

pub(super) fn merged_metadata(event: &LoggerEvent) -> MetadataMap {
    let mut merged: MetadataMap = (*event.litellm_metadata).clone();
    if let Ok(Json::Object(recorded)) =
        serde_json::to_value(&event.payload.metadata).and_then(serde_json::from_value::<Json>)
    {
        for (key, value) in recorded {
            if !matches!(value, Json::Null) {
                let _inserted = merged.entry(key).or_insert(value);
            }
        }
    }
    merged
}

fn scope_metadata(payload: &StandardLoggingPayload, merged: &MetadataMap) -> ScopeMetadata {
    ScopeMetadata {
        user_api_key_hash: payload.metadata.user_api_key_hash.clone(),
        user_api_key_user_id: payload.metadata.user_api_key_user_id.clone(),
        user_api_key_team_id: payload.metadata.user_api_key_team_id.clone(),
        user_api_key_org_id: payload.metadata.user_api_key_org_id.clone(),
        user_api_key_project_id: payload.metadata.user_api_key_project_id.clone(),
        user_api_key_end_user_id: payload.metadata.user_api_key_end_user_id.clone(),
        agent_id: metadata_text(merged, "agent_id"),
        session_id: (!payload.session_id.is_empty()).then(|| payload.session_id.clone()),
        trace_id: (!payload.trace_id.is_empty()).then(|| payload.trace_id.clone()),
    }
}

pub(super) fn metadata_text(metadata: &MetadataMap, key: &str) -> Option<String> {
    match metadata.get(key) {
        Some(Json::Text(text)) if !text.is_empty() => Some(text.clone()),
        Some(
            Json::Text(_)
            | Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_),
        )
        | None => None,
    }
}
