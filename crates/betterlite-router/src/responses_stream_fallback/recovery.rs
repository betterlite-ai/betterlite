use super::adoption::Streamed;
use super::continuation;
use super::ports::{FallbackResponse, FallbackStream, chain};
use super::{FallbackState, Phase, ResponsesStreamFallback, ResponsesStreamFallbackError, Step};
use crate::chat_stream_fallback::adoption::prepare;
use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::chat_stream_fallback::responses_usage::partial_responses_usage;
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::fallback_plans::groups::fallbacks_disabled_for_request;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponseApiUsage;
const ORIGINAL_FUNCTION: &str = "_ageneric_api_call_with_fallbacks_responses_attempt";
// Router._aresponses_streaming_iterator's recovery from a failed first attempt.
pub(super) async fn recover(service: &mut ResponsesStreamFallback, failure: StreamFailure) -> Step {
    let ErrorClass::MidStreamFallback(details) = &failure.class else {
        let error = raised(&failure);
        return Step::Failed(fail_attempt(service, error).await);
    };
    let generated = if details.is_pre_first_chunk || details.generated_content.is_empty() {
        None
    } else {
        Some(details.generated_content.clone())
    };
    let usage = partial_responses_usage(
        &service.primary.collected_chunks(),
        service.primary.completed_response().as_ref(),
    );
    let launch = match prepare_launch(service, failure, generated.as_deref()) {
        Ok(launch) => launch,
        Err(error) => return Step::Failed(fail_attempt(service, error).await),
    };
    match service.launcher.launch(launch).await {
        Ok(FallbackResponse::Stream(stream)) => install(service, stream, usage),
        Ok(FallbackResponse::NonStreaming {
            response,
            hidden_params,
        }) => {
            let prepared = prepare(hidden_params);
            service.adopt(&prepared);
            service.phase = Phase::Empty;
            Step::Deliver(Streamed::Response(response))
        }
        Err(stream_failure) => Step::Failed(fail_attempt(service, raised(&stream_failure)).await),
    }
}
fn install(
    service: &mut ResponsesStreamFallback,
    stream: Box<dyn FallbackStream>,
    usage: Option<ResponseApiUsage>,
) -> Step {
    let prepared = prepare(stream.hidden_params());
    service.adopt(&prepared);
    service.fallback = Some(FallbackState {
        stream,
        prepared,
        usage,
    });
    service.phase = Phase::Fallback;
    Step::Queued
}
fn prepare_launch(
    service: &mut ResponsesStreamFallback,
    failure: StreamFailure,
    generated: Option<&str>,
) -> Result<Launch, ResponsesStreamFallbackError> {
    let model_group = service.arguments.model_group.clone();
    service.kwargs.insert(
        String::from("original_function"),
        Json::Text(ORIGINAL_FUNCTION.to_owned()),
    );
    if let Some(text) = generated {
        let rewritten = continuation::continuation_input(service.kwargs.get("input"), text)?;
        service.kwargs.insert(String::from("input"), rewritten);
    }
    update_kwargs_before_fallbacks(
        &mut service.kwargs,
        &model_group,
        &service.arguments.aliases,
        "litellm_metadata",
    )?;
    let (fallbacks, context_window_fallbacks, content_policy_fallbacks) = chains(service);
    let raw_disable = matches!(
        service.kwargs.get("disable_fallbacks"),
        Some(Json::Bool(true))
    );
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
fn chains(service: &ResponsesStreamFallback) -> (Json, Json, Json) {
    let arguments = &service.arguments;
    (
        chain(&service.kwargs, "fallbacks", &arguments.fallbacks),
        chain(
            &service.kwargs,
            "context_window_fallbacks",
            &arguments.context_window_fallbacks,
        ),
        chain(
            &service.kwargs,
            "content_policy_fallbacks",
            &arguments.content_policy_fallbacks,
        ),
    )
}
pub(super) async fn fail_attempt(
    service: &mut ResponsesStreamFallback,
    error: ResponsesStreamFallbackError,
) -> ResponsesStreamFallbackError {
    if !service.fallback_yielded {
        service.ready.append(&mut service.held);
    }
    service.stop(error).await
}
pub(super) fn raised(failure: &StreamFailure) -> ResponsesStreamFallbackError {
    ResponsesStreamFallbackError::Raised {
        class: failure
            .original
            .clone()
            .unwrap_or_else(|| failure.class.clone()),
    }
}
fn trigger(failure: StreamFailure) -> ErrorClass {
    match failure.original {
        Some(class @ ErrorClass::ContentPolicyViolation(_)) => class,
        Some(_) | None => failure.class,
    }
}
