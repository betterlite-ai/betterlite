use std::mem::take;

use betterlite_core::api::messages_options::refusal::safeguard_refusal_error;
use betterlite_core::api::messages_sse_events::chunk::MessagesStreamError;
use betterlite_core::api::messages_sse_events::render::response_as_sse_events;
use betterlite_error::error::details::{ApiDetails, MidStreamFallbackDetails, MidStreamStatus};
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::ports::{Arguments, FallbackResponse, FallbackStream, chain};
use super::{
    FallbackState, NativeStreamFallback, NativeStreamFallbackError, PROVIDER, Phase, Step,
};
use crate::chat_stream_fallback::adoption::prepare;
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::fallback_plans::groups::fallbacks_disabled_for_request;

const ORIGINAL_FUNCTION: &str = "_ageneric_api_call_with_fallbacks_anthropic_messages_attempt";

// Router._aanthropic_messages_streaming_iterator's recovery from a failed first attempt.
pub(super) async fn recover(service: &mut NativeStreamFallback, failure: StreamFailure) -> Step {
    if let ErrorClass::MidStreamFallback(details) = &failure.class
        && (service.has_generated_content || !details.is_pre_first_chunk)
    {
        service.ready.extend(take(&mut service.held));
        return Step::Failed(raised(&failure));
    }
    if service.has_generated_content {
        return Step::Failed(raised(&failure));
    }
    let is_mid_stream = matches!(&failure.class, ErrorClass::MidStreamFallback(_));
    let fallback_error = if is_mid_stream {
        failure
    } else {
        match fallback_error_for_raised(&failure.class, &service.arguments.model_group) {
            Some(wrapped) => wrapped,
            None => return Step::Failed(raised(&failure)),
        }
    };
    attempt(service, fallback_error).await
}

// _anthropic_stream_fallback_error_for_raised: a retriable plain raise becomes the pre-first-chunk envelope.
fn fallback_error_for_raised(class: &ErrorClass, model: &str) -> Option<StreamFailure> {
    let status = class.metadata().status_code;
    if status != 429 && status < 500 {
        return None;
    }
    let message = class_message(class);
    let details = MidStreamFallbackDetails {
        context: context(&message, model),
        original_status: MidStreamStatus(status),
        generated_content: String::new(),
        is_pre_first_chunk: true,
    };
    Some(StreamFailure {
        class: ErrorClass::MidStreamFallback(Box::new(details)),
        original: Some(class.clone()),
    })
}

// The provider error frame the iterator detected: an APIError carries the event's own status.
pub(super) fn detected_error(error: &MessagesStreamError, model: &str) -> StreamFailure {
    let api = ErrorClass::Api(Box::new(ApiDetails {
        context: context(&error.message, model),
        status: error.status,
    }));
    let details = MidStreamFallbackDetails {
        context: context(&error.message, model),
        original_status: MidStreamStatus(error.status),
        generated_content: String::new(),
        is_pre_first_chunk: true,
    };
    StreamFailure {
        class: ErrorClass::MidStreamFallback(Box::new(details)),
        original: Some(api),
    }
}

// The safeguard refusal frame, wrapped so the content-policy branch of the walk sees its own exception.
pub(super) fn detected_refusal(details: &Json, model: &str) -> Option<StreamFailure> {
    let Json::Object(stop_details) = details else {
        return None;
    };
    let refusal = safeguard_refusal_error(model, stop_details);
    let message = class_message(&refusal);
    let envelope = MidStreamFallbackDetails {
        context: context(&message, model),
        original_status: MidStreamStatus(refusal.metadata().status_code),
        generated_content: String::new(),
        is_pre_first_chunk: true,
    };
    Some(StreamFailure {
        class: ErrorClass::MidStreamFallback(Box::new(envelope)),
        original: Some(refusal),
    })
}

pub(super) fn raised(failure: &StreamFailure) -> NativeStreamFallbackError {
    NativeStreamFallbackError::Raised {
        class: failure
            .original
            .clone()
            .unwrap_or_else(|| failure.class.clone()),
    }
}

async fn attempt(service: &mut NativeStreamFallback, error: StreamFailure) -> Step {
    let launch = match prepare_launch(service, error) {
        Ok(launch) => launch,
        Err(preparation) => {
            return Step::Failed(
                service
                    .stop(NativeStreamFallbackError::Preparation(preparation))
                    .await,
            );
        }
    };
    match service.launcher.launch(launch).await {
        Ok(FallbackResponse::Stream(stream)) => install(service, stream),
        Ok(FallbackResponse::NonStreaming(response)) => synthesize(service, response).await,
        Err(failure) => Step::Failed(service.stop(raised(&failure)).await),
    }
}

fn install(service: &mut NativeStreamFallback, stream: Box<dyn FallbackStream>) -> Step {
    let prepared = prepare(stream.hidden_params());
    service.merge_hidden(&prepared);
    service.source_model = stream.model();
    service.fallback = Some(FallbackState { stream });
    service.phase = Phase::Fallback;
    Step::Queued
}

// anthropic_messages_response_as_sse_events: a complete response becomes the lifecycle a stream would send.
async fn synthesize(service: &mut NativeStreamFallback, response: Box<Json>) -> Step {
    service.merge_hidden(&prepare(hidden_params(&response)));
    service.source_model = None;
    match response_as_sse_events(&response) {
        Ok(frames) => {
            service.ready.extend(frames);
            service.phase = Phase::Empty;
            Step::Queued
        }
        Err(error) => {
            let failure = NativeStreamFallbackError::ResponseEvents(error);
            Step::Failed(service.stop(failure).await)
        }
    }
}

// get_hidden_params_dict on a dict: its _hidden_params member when it is an object.
fn hidden_params(response: &Json) -> JsonObject {
    let Json::Object(fields) = response else {
        return JsonObject::new();
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        return JsonObject::new();
    };
    hidden.clone()
}

fn prepare_launch(
    service: &mut NativeStreamFallback,
    failure: StreamFailure,
) -> Result<Launch, FallbackError> {
    let model_group = service.arguments.model_group.clone();
    service.kwargs.insert(
        String::from("original_function"),
        Json::Text(ORIGINAL_FUNCTION.to_owned()),
    );
    update_kwargs_before_fallbacks(
        &mut service.kwargs,
        &model_group,
        &service.arguments.aliases,
        "litellm_metadata",
    )?;
    let (fallbacks, context_window_fallbacks, content_policy_fallbacks) = chains(service);
    let raw_disable = service.kwargs.get("disable_fallbacks") == Some(&Json::Bool(true));
    let request_metadata = metadata::request_metadata(&service.kwargs);
    Ok(Launch {
        failure: trigger(failure),
        kwargs: service.kwargs.clone(),
        model_group,
        fallbacks,
        context_window_fallbacks,
        content_policy_fallbacks,
        include_fallback_errors: metadata::include_fallback_errors(&service.kwargs),
        disable_fallbacks: fallbacks_disabled_for_request(&request_metadata, raw_disable),
    })
}

fn chains(service: &NativeStreamFallback) -> (Json, Json, Json) {
    let arguments: &Arguments = &service.arguments;
    let kwargs = &service.kwargs;
    (
        chain(kwargs, "fallbacks", &arguments.fallbacks),
        chain(
            kwargs,
            "context_window_fallbacks",
            &arguments.context_window_fallbacks,
        ),
        chain(
            kwargs,
            "content_policy_fallbacks",
            &arguments.content_policy_fallbacks,
        ),
    )
}

// The content-policy dispatch branch matches on the trigger's own type, so a refusal unwraps its envelope.
fn trigger(failure: StreamFailure) -> ErrorClass {
    match failure.original {
        Some(class @ ErrorClass::ContentPolicyViolation(_)) => class,
        Some(_) | None => failure.class,
    }
}

fn context(message: &str, model: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: Some(model.to_owned()),
        provider: Some(PROVIDER.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}
