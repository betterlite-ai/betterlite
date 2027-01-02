mod call;
pub(crate) mod own_call;
pub(crate) mod tests;

use std::sync::{Arc, PoisonError};

use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_logging::logging_failure::{FailureClock as _, FailureReport};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::LoggingState;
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
use betterlite_sdk::router_call_types::RouterCallType;
use chrono::{DateTime, FixedOffset};

use self::call::AttemptCall;
use crate::app::inference::failure_logging::FailureExit;

// The @client wrapper's two steps around one router attempt, over the failure exit the router assembly holds.
pub struct AttemptLogging {
    pub(crate) exit: Arc<FailureExit>,
}

impl AttemptLogging {
    // the wrapper's start_time, taken before the attempt writes the merged deployment onto the passed object; a generic attempt names its call type
    pub(crate) fn stamp(
        &self,
        handle: &LoggingHandle,
        request: &RequestMap,
        call_type: Option<&str>,
    ) -> Result<DateTime<FixedOffset>, CallError> {
        let started = self.exit.runtime.clock.now();
        write_attempt(handle, request, call_type)?;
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
    if !matches!(request.get("model"), Some(Json::Text(_))) {
        return Err(field_error("model", "a string"));
    }
    write_attempt(handle, request, None)
}

fn write_attempt(
    handle: &LoggingHandle,
    request: &RequestMap,
    call_type: Option<&str>,
) -> Result<(), CallError> {
    let mut state = handle
        .state
        .lock()
        .map_err(|poisoned| CallError::from(plain_error(&poisoned.to_string())))?;
    stamp_state(&mut state, request, call_type)
}

pub(crate) fn stamp_state(
    state: &mut LoggingState,
    request: &RequestMap,
    call_type: Option<&str>,
) -> Result<(), CallError> {
    let called = call_type.map(AttemptCall::from_name).transpose()?;
    // update_environment_variables keeps the object's model when a direct call, such as a vector store call, passes none
    let model = match request.get("model") {
        None | Some(Json::Null) => None,
        Some(Json::Text(model)) => Some(model.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(field_error("model", "a string"));
        }
    };
    let mut environment = attempt_environment(model, request, called);
    mask_bases(
        &mut environment.litellm_params,
        &mut state.litellm_params,
        request,
    );
    // ChatTarget stamps acompletion for its async leg even when provider resolution fails.
    let sync_stream = called.is_some()
        || matches!(
            environment.litellm_params.get("acompletion"),
            Some(Json::Bool(true))
        );
    if sync_stream && let Some(Json::Bool(stream)) = request.get("stream") {
        state.stream = Some(*stream);
    }
    update_environment_variables(state, &environment.litellm_params, environment.update)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))
}

// what a generic call type's litellm function passes update_environment_variables beside the router's merged kwargs
fn generic_attempt(
    environment: &mut SetupEnvironment,
    request: &RequestMap,
    call_type: AttemptCall,
) {
    let params = &mut environment.litellm_params;
    if let Some(flag) = call_type.async_flag() {
        params.insert(flag.to_owned(), Json::Bool(true));
    }
    select_metadata(params, request, call_type);
    let provider = if let Some(Json::Text(name)) = request.get("custom_llm_provider")
        && !name.is_empty()
    {
        Json::Text(name.clone())
    } else {
        Json::Null
    };
    set_provider(environment, provider);
    if let Some(Json::Text(user)) = request.get("user") {
        environment.update.user = Some(user.clone());
    }
}

fn select_metadata(params: &mut RequestMap, request: &RequestMap, call_type: AttemptCall) {
    let AttemptCall::Routed(
        RouterCallType::Aresponses
        | RouterCallType::Responses
        | RouterCallType::AvectorStoreCreate
        | RouterCallType::VectorStoreCreate
        | RouterCallType::AvectorStoreUpdate
        | RouterCallType::VectorStoreUpdate,
    ) = call_type
    else {
        // A passthrough must clear both metadata buckets from the previous deployment.
        for key in ["metadata", "litellm_metadata"] {
            params.entry(key.to_owned()).or_insert(Json::Null);
        }
        return;
    };
    // These functions bind metadata separately for the provider. Omitting it from the update preserves the request's authenticated metadata.
    let Some(routed) = params.get("litellm_metadata") else {
        params.shift_remove("metadata");
        return;
    };
    // Setup already copied the router bucket when provider metadata was absent or null.
    if let Some(Json::Object(_)) = request.get("metadata") {
        params.insert("metadata".to_owned(), routed.clone());
    }
}

fn set_provider(environment: &mut SetupEnvironment, provider: Json) {
    let key = "custom_llm_provider";
    environment
        .litellm_params
        .insert(key.to_owned(), provider.clone());
    environment
        .update
        .additional_params
        .insert(key.to_owned(), provider);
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

fn attempt_environment(
    model: Option<String>,
    request: &RequestMap,
    call_type: Option<AttemptCall>,
) -> SetupEnvironment {
    let missing_model = model.is_none();
    let mut environment = setup_environment(model.unwrap_or_default(), request);
    if missing_model {
        environment.update.model = None;
    }
    if let Some(called) = call_type {
        generic_attempt(&mut environment, request, called);
    }
    let info = request.get("model_info").cloned().unwrap_or(Json::Null);
    environment
        .litellm_params
        .insert("model_info".to_owned(), info);
    if call_type.is_none() {
        if model_info_id(request).is_none() {
            return environment;
        }
        // Chat provider resolution can fail before the SDK has an environment to log.
        set_provider(&mut environment, Json::Null);
        if let Some(value) = request.get("acompletion") {
            environment
                .litellm_params
                .insert("acompletion".to_owned(), value.clone());
        }
    }
    let private = matches!(request.get("no_log"), Some(Json::Bool(true)))
        || matches!(request.get("no-log"), Some(Json::Bool(true)));
    let params = &mut environment.litellm_params;
    params.insert("no-log".to_owned(), Json::Bool(private));
    params.insert(
        "proxy_server_request".to_owned(),
        logged_proxy_request(request),
    );
    environment
}

// a query-string key in api_base never reaches the callbacks, with or without a picked deployment
fn mask_bases(params: &mut RequestMap, existing: &mut RequestMap, request: &RequestMap) {
    if let Some(base) = request.get("api_base") {
        let logged = match base {
            Json::Text(raw) => Json::Text(mask_api_base(raw)),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                base.clone()
            }
        };
        params.insert("api_base".to_owned(), logged);
    }
    for key in ["metadata", "litellm_metadata"] {
        if let Some(Json::Object(fields)) = params.get_mut(key).or_else(|| existing.get_mut(key))
            && let Some(Json::Text(base)) = fields.get_mut("api_base")
        {
            *base = mask_api_base(base);
        }
    }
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
