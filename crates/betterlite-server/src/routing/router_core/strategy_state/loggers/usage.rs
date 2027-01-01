use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_router::usage_routing::record::{SuccessUse, record_success};
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router::usage_v2_accounting::success::{
    HiddenParams, StandardLoggingObject, SuccessEvent,
};

use super::{USAGE_NAME, USAGE_V2_NAME, litellm_params};
use crate::routing::router_core::rpm::Clock;
use crate::routing::router_core::strategy_state::UsageV2PreCall;

// LowestTPMLoggingHandler: the group's minute windows in Router.cache, which the rpm check reads too
pub struct UsageLogger {
    pub windows: Arc<dyn UsageWindows + Send + Sync>,
    // routing_strategy_args.ttl, one minute unless the config names another
    pub ttl_seconds: i64,
    pub clock: Clock,
}

impl UsageLogger {
    // log_success_event and async_log_success_event run the same read-modify-write
    fn record(&self, event: &LoggerEvent) {
        let params = litellm_params(event);
        let success = SuccessUse {
            call_type: Some(event.payload.call_type.as_str()),
            litellm_params: &params,
            total_tokens: reported_tokens(event),
        };
        record_success(
            self.windows.as_ref(),
            self.ttl_seconds,
            (self.clock)(),
            &success,
        );
    }
}

// response_obj["usage"]["total_tokens"]: a logged reply without usage raises there, so the handler writes nothing
fn reported_tokens(event: &LoggerEvent) -> Option<i64> {
    let Some(Json::Object(response)) = &event.payload.response else {
        return Some(event.payload.total_tokens);
    };
    match response.get("usage") {
        Some(Json::Object(usage)) if usage.contains_key("total_tokens") => {
            Some(event.payload.total_tokens)
        }
        Some(
            Json::Object(_)
            | Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_),
        )
        | None => None,
    }
}

#[async_trait]
impl CallbackLogger for UsageLogger {
    fn callback_name(&self) -> &str {
        USAGE_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.record(event);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.record(&event);
        Ok(())
    }
}

// LowestTPMLoggingHandler_v2's success hooks, over the accounting and clock its rpm check reads
pub struct UsageV2Logger {
    pub check: Arc<UsageV2PreCall>,
}

// kwargs["standard_logging_object"]: the group, the deployment, the provider model and the tokens the payload logged
fn logged(event: &LoggerEvent) -> SuccessEvent<'_> {
    let payload = &event.payload;
    SuccessEvent {
        call_type: Some(payload.call_type.as_str()),
        standard_logging_object: Some(StandardLoggingObject {
            model_group: payload.model_group.as_deref(),
            hidden_params: HiddenParams {
                litellm_model_name: payload.hidden_params.litellm_model_name.as_deref(),
            },
            model_id: payload.model_id.as_deref(),
            total_tokens: payload.total_tokens,
        }),
    }
}

#[async_trait]
impl CallbackLogger for UsageV2Logger {
    fn callback_name(&self) -> &str {
        USAGE_V2_NAME
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        let now = (self.check.clock)();
        let _tpm_key = self.check.accounting.log_success_now(&logged(event), now);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let now = (self.check.clock)();
        let _tpm_key = self
            .check
            .accounting
            .log_success(&logged(&event), now)
            .await;
        Ok(())
    }
}
