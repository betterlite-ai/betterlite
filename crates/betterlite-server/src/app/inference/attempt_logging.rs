pub(crate) mod tests;

use std::sync::{Arc, PoisonError};

use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::update_environment_variables;
use betterlite_models::decisions::Json;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::function_setup::environment::{
    SetupEnvironment, setup_environment,
};
use betterlite_sdk::call_wrapper::error::{
    CallError, class_name, class_status, field_error, plain_error,
};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset};

use crate::app::inference::failure_logging::FailureExit;

// The @client wrapper's two steps around one router attempt, over the failure exit the router assembly holds.
pub struct AttemptLogging {
    pub(crate) exit: Arc<FailureExit>,
}

impl AttemptLogging {
    // the wrapper's start_time, taken before the attempt writes the deployment the router merged in onto the passed object
    pub(crate) fn stamp(
        &self,
        handle: &LoggingHandle,
        request: &RequestMap,
    ) -> Result<DateTime<FixedOffset>, CallError> {
        let started = self.exit.runtime.clock.now();
        // a direct call without a model, such as a vector store call, merged no deployment to write
        if !matches!(request.get("model"), None | Some(Json::Null)) {
            record_attempt(handle, request)?;
        }
        Ok(started)
    }

    // failure_handler and async_failure_handler before the router retries; should_run_logging keeps it to the first failed attempt on the object
    pub(crate) async fn failed(
        &self,
        handle: &LoggingHandle,
        class: &ErrorClass,
        headers: Option<&ResponseHeaders>,
        started: DateTime<FixedOffset>,
    ) {
        let ended = self.exit.runtime.clock.now();
        let mut exception = exception_facts(class, headers);
        // The blocking SDK can leave the provider empty, even on a timeout before headers.
        if matches!(exception.llm_provider.as_deref(), None | Some("")) {
            let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            exception
                .llm_provider
                .clone_from(&state.custom_llm_provider);
        }
        let report = FailureReport {
            exception: Arc::new(exception),
            traceback: String::new(),
            start_time: Some(started),
            end_time: Some(ended),
        };
        // The retry must see the cooldown before it picks a deployment and overwrites this attempt's state.
        self.exit.log_call(&handle.state, report).await;
    }
}

// main.py's update_environment_variables on the passed logging object, with the model_info and api_base the router wrote
pub(in crate::app::inference) fn record_attempt(
    handle: &LoggingHandle,
    request: &RequestMap,
) -> Result<(), CallError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string"));
    };
    let environment = attempt_environment(model.clone(), request);
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| CallError::from(plain_error(&poisoned.to_string())))?;
    update_environment_variables(&mut state, &environment.litellm_params, environment.update)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))
}

// Only the end-user fallback and user-agent tags are needed. Never copy credentials or the rest of the body.
fn logged_proxy_request(request: &RequestMap) -> Json {
    let Some(Json::Object(proxy)) = request.get("proxy_server_request") else {
        return Json::Null;
    };
    let mut logged = RequestMap::new();
    for (section, field) in [("body", "user"), ("headers", "user-agent")] {
        if let Some(Json::Object(fields)) = proxy.get(section)
            && let Some(Json::Text(value)) = fields.get(field)
        {
            let selected = RequestMap::from([(field.to_owned(), Json::Text(value.clone()))]);
            logged.insert(section.to_owned(), Json::Object(selected));
        }
    }
    Json::Object(logged)
}

fn attempt_environment(model: String, request: &RequestMap) -> SetupEnvironment {
    let mut environment = setup_environment(model, request);
    let params = &mut environment.litellm_params;
    if let Some(info) = request.get("model_info") {
        params.insert("model_info".to_owned(), info.clone());
    }
    if model_info_id(request).is_none() {
        if let Some(base) = request.get("api_base") {
            params.insert("api_base".to_owned(), base.clone());
        }
        return environment;
    }
    let private = matches!(request.get("no-log"), Some(Json::Bool(true)));
    params.insert("no-log".to_owned(), Json::Bool(private));
    // Provider resolution can fail before the SDK has an environment to log.
    params.insert("custom_llm_provider".to_owned(), Json::Null);
    environment
        .update
        .additional_params
        .insert("custom_llm_provider".to_owned(), Json::Null);
    params.insert(
        "proxy_server_request".to_owned(),
        logged_proxy_request(request),
    );
    if let Some(value) = request.get("acompletion") {
        params.insert("acompletion".to_owned(), value.clone());
    }
    if let Some(Json::Text(base)) = request.get("api_base") {
        params.insert("api_base".to_owned(), Json::Text(mask_api_base(base)));
    }
    for key in ["metadata", "litellm_metadata"] {
        if let Some(Json::Object(fields)) = params.get_mut(key)
            && let Some(Json::Text(base)) = fields.get_mut("api_base")
        {
            *base = mask_api_base(base);
        }
    }
    environment
}

// the exception LiteLLM's exception_type raises, with the class's provider, code and rate limit facts and the provider's headers
fn exception_facts(class: &ErrorClass, headers: Option<&ResponseHeaders>) -> ExceptionFacts {
    let metadata = class.metadata();
    let mut facts = failure_facts(class_name(class), class_message(class), class_status(class));
    facts.llm_provider = metadata.provider;
    facts.code = metadata.openai_code;
    facts.category = metadata.rate_limit_category.map(|category| {
        match category {
            RateLimitCategory::VendorRateLimit => "vendor_rate_limit",
            RateLimitCategory::VendorBatchRateLimit => "vendor_batch_rate_limit",
            RateLimitCategory::LitellmRateLimit => "litellm_rate_limit",
            RateLimitCategory::LitellmBatchRateLimit => "litellm_batch_rate_limit",
        }
        .to_owned()
    });
    facts.rate_limit_type = metadata.rate_limit_dimension.map(|dimension| {
        match dimension {
            RateLimitDimension::Requests => "requests",
            RateLimitDimension::Tokens => "tokens",
            RateLimitDimension::ConcurrentRequests => "concurrent_requests",
            RateLimitDimension::Budget => "budget",
            RateLimitDimension::MaxIterations => "max_iterations",
        }
        .to_owned()
    });
    facts.litellm_response_headers = headers.map(|provided| provided.0.clone());
    facts
}
