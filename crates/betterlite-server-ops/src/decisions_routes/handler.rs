use std::future::Future;

use axum::Json as AxumJson;
use axum::extract::{Extension, Request, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

use super::body;
use super::error::DecisionsRouteError;
use super::state::{
    DecisionRoute, DecisionsRouteState, DispatchAnswer, DispatchInput, ExceptionInput,
    PreCallInput, PreparationInput, PreparedDecision, ResponseHeadersInput, SuccessHookInput,
};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, LoggingHeaderView};

pub(crate) async fn handle(
    State(state): State<DecisionsRouteState>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let route = if request.uri().path().ends_with("/systemone") {
        DecisionRoute::SystemOne
    } else {
        DecisionRoute::Decisions
    };
    serve(&state, &context, route, request).await
}

async fn serve(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    route: DecisionRoute,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let raw = match body::read(body).await {
        Ok(raw) => raw,
        Err(error) => {
            let empty = RequestData::new();
            return fail(state, caller, &empty, error).await;
        }
    };
    if let Err(error) = body::validate(route, &raw) {
        return fail(state, caller, &raw, error).await;
    }
    let mut advanced = match advance(state, caller, route, &parts, raw).await {
        Ok(advanced) => advanced,
        Err(failure) => {
            let StageFailure { data, error } = *failure;
            return fail(state, caller, &data, error).await;
        }
    };
    match finish(state, caller, &mut advanced, &parts).await {
        Ok(response) => response,
        Err(error) => fail(state, caller, &advanced.hooked, error).await,
    }
}

// the stages' output: what preparation handed on, the hooked data and the dispatch answer the success step transforms
struct Advanced {
    prepared: PreparedDecision,
    hooked: RequestData,
    answer: DispatchAnswer,
}

// the failure carries a copy of the data the failing stage was given, which is what the failure hook reports; boxed to keep the Err variant under result_large_err's 128-byte cap
struct StageFailure {
    data: RequestData,
    error: DecisionsRouteError,
}

async fn fail(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    data: &RequestData,
    error: DecisionsRouteError,
) -> Response {
    state
        .exception_handler
        .answer(ExceptionInput {
            caller,
            data,
            error,
        })
        .await
}

async fn advance(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    route: DecisionRoute,
    parts: &Parts,
    raw: RequestData,
) -> Result<Advanced, Box<StageFailure>> {
    let prepared = stage(
        state.preparation.prepare(PreparationInput {
            caller,
            data: &raw,
            request: parts,
        }),
        &raw,
    )
    .await?;
    let hooked = stage(
        state.preparation.pre_call_hook(PreCallInput {
            caller,
            data: &prepared.data,
            route,
        }),
        &prepared.data,
    )
    .await?;
    let answer = stage(
        state.dispatch.dispatch(DispatchInput {
            caller,
            data: &hooked,
            route,
        }),
        &hooked,
    )
    .await?;
    Ok(Advanced {
        prepared,
        hooked,
        answer,
    })
}

// LiteLLM's non-streaming success tail: the status row, the post-call hook's replacement, get_custom_headers, the stripped hidden params and the response-header hook
async fn finish(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    advanced: &mut Advanced,
    parts: &Parts,
) -> Result<Response, DecisionsRouteError> {
    state
        .hooks
        .update_request_status(&advanced.prepared.call_id, "success");
    let rewritten = state
        .hooks
        .post_call_success_hook(SuccessHookInput {
            caller,
            data: &mut advanced.hooked,
            call_id: &advanced.prepared.call_id,
            answer: &advanced.answer,
        })
        .await?;
    let headers = success_headers(
        state.timing,
        &advanced.prepared,
        &advanced.hooked,
        &advanced.answer,
        &rewritten,
    );
    let body = without_hidden_params(rewritten.response);
    let callback = state
        .hooks
        .post_call_response_headers_hook(ResponseHeadersInput {
            caller,
            data: &advanced.hooked,
            response: &body,
            request_headers: &parts.headers,
        })
        .await;
    let mut response = (StatusCode::OK, AxumJson(body)).into_response();
    response.headers_mut().extend(headers);
    response.headers_mut().extend(callback);
    Ok(response)
}

fn success_headers(
    timing: DetailedTiming,
    prepared: &PreparedDecision,
    data: &RequestData,
    answer: &DispatchAnswer,
    rewritten: &DispatchAnswer,
) -> HeaderMap {
    let request_data = request_map(data);
    // the deployment header reads the live logging view the router wrote during dispatch, which the hook's answer carries on
    let logging = rewritten.logging.as_ref();
    custom_headers(
        &header_input(
            prepared,
            &request_data,
            &answer.hidden_params,
            &rewritten.hidden_params,
            logging,
        ),
        timing,
    )
}

// LiteLLM reads the identity headers off the dispatch hidden params, the timing and extra headers off the post-call hook's refreshed ones, and the model name off the logging view dispatch recorded the deployment in
fn header_input(
    prepared: &PreparedDecision,
    request_data: &JsonMap,
    before: &JsonMap,
    after: &JsonMap,
    logging: Option<&LoggingHeaderView>,
) -> CustomHeadersInput {
    CustomHeadersInput {
        key: prepared.key.clone(),
        call_id: Some(prepared.call_id.clone()),
        model_id: model_id(before, request_data),
        cache_key: hidden_text(before, "cache_key"),
        api_base: hidden_text(before, "api_base"),
        version: prepared.version.clone(),
        model_region: prepared.key.allowed_model_region.clone(),
        response_cost: before.get("response_cost").cloned(),
        hidden_params: after.clone(),
        fastest_batch: before
            .get("fastest_response_batch_completion")
            .and_then(JsonValue::as_bool),
        request_data: request_data.clone(),
        timeout: None,
        logging: logging.cloned(),
        read_timing_from_logging: true,
        extra: additional_headers(after),
    }
}

fn hidden_text(hidden: &JsonMap, field: &str) -> Option<String> {
    hidden
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

// LiteLLM's _get_model_id_from_response: the hidden params' model id, then litellm_metadata.model_info.id
fn model_id(hidden: &JsonMap, data: &JsonMap) -> Option<String> {
    if let Some(model) = hidden.get("model_id").and_then(JsonValue::as_str) {
        return Some(model.to_owned());
    }
    data.get("litellm_metadata")?
        .get("model_info")?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

fn request_map(data: &RequestData) -> JsonMap {
    let Ok(JsonValue::Object(fields)) = serde_json::to_value(data) else {
        return JsonMap::new();
    };
    fields
}

fn additional_headers(hidden: &JsonMap) -> Vec<(String, JsonValue)> {
    let Some(JsonValue::Object(headers)) = hidden.get("additional_headers") else {
        return Vec::new();
    };
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn without_hidden_params(mut body: Json) -> Json {
    if let Json::Object(fields) = &mut body {
        fields.shift_remove("_hidden_params");
    }
    body
}

async fn stage<Out, Work>(outcome: Work, data: &RequestData) -> Result<Out, Box<StageFailure>>
where
    Work: Future<Output = Result<Out, DecisionsRouteError>>,
{
    match outcome.await {
        Ok(next) => Ok(next),
        Err(error) => Err(Box::new(StageFailure {
            data: data.clone(),
            error,
        })),
    }
}
