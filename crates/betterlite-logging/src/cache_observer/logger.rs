use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};

use super::WireRequest;
use super::observer::{PromptCacheObserver, SuccessEvent};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall};

mod tests;

const CALLBACK_NAME: &str = "PromptCacheObserver";

struct CompletionFlags {
    cache_hit: Option<bool>,
    response_complete: bool,
}

// LiteLLM's PromptCacheObserver as a CustomLogger over the one observer the builtin hook also carries
pub struct PromptCacheLogger {
    pub observer: Arc<PromptCacheObserver>,
}

#[async_trait]
impl CallbackLogger for PromptCacheLogger {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let Some(upstream) = call.upstream.as_deref() else {
            return Ok(());
        };
        let details = &call.call_details;
        let Some(first_api_call_start_time) =
            first_call_start(details.get("first_api_call_start_time"))
        else {
            return Ok(());
        };
        let Some(flags) = completion_flags(
            details.get("cache_hit"),
            details.get("prompt_cache_response_complete"),
        ) else {
            return Ok(());
        };
        let wire = WireRequest {
            url: &upstream.request.url,
            headers: &upstream.request.headers,
            body: &upstream.request.body,
        };
        let success = SuccessEvent {
            payload: event.payload.as_ref(),
            wire,
            response: &call.response,
            first_api_call_start_time,
            status_code: upstream.status_code,
            cache_hit: flags.cache_hit,
            stream: event.stream,
            prompt_cache_response_complete: flags.response_complete,
        };
        self.observer.async_log_success_event(&success).await;
        Ok(())
    }
}

fn first_call_start(value: Option<&Json>) -> Option<DateTime<FixedOffset>> {
    let Some(Json::Text(text)) = value else {
        return None;
    };
    DateTime::parse_from_rfc3339(text.as_str()).ok()
}

const fn completion_flags(
    hit_value: Option<&Json>,
    complete_value: Option<&Json>,
) -> Option<CompletionFlags> {
    let cache_hit = match hit_value {
        None | Some(Json::Null) => None,
        Some(Json::Bool(hit)) => Some(*hit),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => return None,
    };
    let response_complete = match complete_value {
        None | Some(Json::Null) => false,
        Some(Json::Bool(complete)) => *complete,
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => return None,
    };
    Some(CompletionFlags {
        cache_hit,
        response_complete,
    })
}
