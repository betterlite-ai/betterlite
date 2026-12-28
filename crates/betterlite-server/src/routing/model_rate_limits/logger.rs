use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_router::io_token_reservations::usage::{
    ReconcileUsage, UsageTokens, resolve_reconcile_usage,
};
use betterlite_router::model_rate_limits::service::SuccessUsage;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_tokenizer::reservation::RequestBody;

use crate::routing::router_core::RouterServices;

mod tests;

// the callback name LiteLLM reports for the check, its class name
const CALLBACK_NAME: &str = "ModelRateLimitingCheck";

// ModelRateLimitingCheck's logging hooks, over the services whose model_rate_limits stage reads the same check
pub struct ModelRateLimitLogger {
    pub services: Arc<RouterServices>,
}

// set_optional_pre_call_checks removes the callback with the check, so while enforce_model_rate_limits is off no hook counts
#[async_trait]
impl CallbackLogger for ModelRateLimitLogger {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        if let Some(check) = self.services.model_rate_limits() {
            check.reconcile_success(&mut reservation_fields(event), reconcile_usage(event));
            check.log_success_event(&success_usage(event));
        }
        Ok(())
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        if let Some(check) = self.services.model_rate_limits() {
            check.log_failure_event(&mut reservation_fields(event));
        }
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(check) = self.services.model_rate_limits() {
            let mut fields = reservation_fields(&event);
            check
                .async_reconcile_success(&mut fields, reconcile_usage(&event))
                .await;
            check.async_log_success_event(&success_usage(&event)).await;
        }
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        if let Some(check) = self.services.model_rate_limits() {
            let mut fields = reservation_fields(&event);
            check.async_log_failure_event(&mut fields).await;
        }
        Ok(())
    }
}

// the pre-call check keys its tpm counter on model_info.id and litellm_params.model, which the payload logs as model_id and hidden_params.litellm_model_name
fn success_usage(event: &LoggerEvent) -> SuccessUsage<'_> {
    let payload = &event.payload;
    SuccessUsage {
        model_id: payload.model_id.as_deref(),
        model: payload.hidden_params.litellm_model_name.as_deref(),
        total_tokens: payload.total_tokens,
    }
}

// _resolve_reconcile_usage_tokens: the response's usage wins, then the payload's own prompt and completion counts
fn reconcile_usage(event: &LoggerEvent) -> ReconcileUsage {
    let payload = &event.payload;
    let reported = match &payload.response {
        Some(Json::Object(response)) => response.get("usage").and_then(UsageTokens::from_usage),
        Some(_) | None => None,
    };
    // LiteLLM's StandardLoggingMetadata has no cache_read_input_tokens key, so the payload copy subtracts no cached tokens
    let logged = UsageTokens {
        prompt_tokens: payload.prompt_tokens,
        completion_tokens: payload.completion_tokens,
        cached_tokens: 0,
    };
    resolve_reconcile_usage(reported, Some(logged))
}

// the pre-call stashes its io reservation in the request metadata, which the event carries as litellm_params.metadata
fn reservation_fields(event: &LoggerEvent) -> RequestBody {
    RequestBody::from([(
        String::from("metadata"),
        Json::Object((*event.litellm_metadata).clone()),
    )])
}
