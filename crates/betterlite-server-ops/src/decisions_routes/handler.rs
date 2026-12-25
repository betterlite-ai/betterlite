use std::sync::Mutex;

use axum::Json as AxumJson;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::{json_error, unauthenticated};
use betterlite_server_guardrails::failure_hook::ports::RequestStatus;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

use super::body;
use super::error::DecisionsRouteError;
use super::headers::success_headers;
use super::state::{
    DecisionRoute, DecisionsRouteState, DispatchAnswer, DispatchInput, ExceptionInput,
    PreCallInput, PreparationInput, PreparedDecision, ResponseHeadersInput, SuccessHookInput,
};

pub(crate) async fn handle(
    State(state): State<DecisionsRouteState>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    // the UserAPIKeyAuth user_api_key_auth resolved, which every hook and the exception handler take
    let key = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(key) => key,
        Err(error) => {
            tracing::error!(%error, "the caller's key could not be built");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "internal_server_error",
                "500",
            );
        }
    };
    let route = if request.uri().path().ends_with("/systemone") {
        DecisionRoute::SystemOne
    } else {
        DecisionRoute::Decisions
    };
    serve(&state, &key, route, request).await
}

// what every stage reads about the call besides its data
struct Call<'call> {
    key: &'call UserAPIKeyAuth,
    route: DecisionRoute,
    parts: &'call Parts,
}

async fn serve(
    state: &DecisionsRouteState,
    key: &UserAPIKeyAuth,
    route: DecisionRoute,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let call = Call {
        key,
        route,
        parts: &parts,
    };
    let raw = match body::read(body).await {
        Ok(raw) => raw,
        Err(error) => {
            let empty = RequestData::new();
            return fail(state, &call, &empty, None, error).await;
        }
    };
    if let Err(error) = body::validate(route, &raw) {
        return fail(state, &call, &raw, None, error).await;
    }
    let mut advanced = match advance(state, &call, raw).await {
        Ok(advanced) => advanced,
        Err(answered) => return *answered,
    };
    match finish(state, &call, &mut advanced).await {
        Ok(response) => response,
        Err(error) => {
            let logging = Some(advanced.prepared.logging.as_ref());
            fail(state, &call, &advanced.hooked, logging, error).await
        }
    }
}

// the stages' output: what preparation handed on, the hooked data and the dispatch answer the success step transforms
struct Advanced {
    prepared: PreparedDecision,
    hooked: RequestData,
    answer: DispatchAnswer,
}

// the exception handler reports the data the failing stage was given and the pre-call logging object once it exists
async fn fail(
    state: &DecisionsRouteState,
    call: &Call<'_>,
    data: &RequestData,
    logging: Option<&Mutex<LoggingState>>,
    error: DecisionsRouteError,
) -> Response {
    state
        .exception_handler
        .answer(ExceptionInput {
            key: call.key,
            data,
            error,
            route: call.route,
            request: call.parts,
            logging,
        })
        .await
}

// preparation, the pre-call hook and dispatch; the error is the answer, since dispatch answers its own failures; boxed to keep the Err variant under result_large_err's 128-byte cap
async fn advance(
    state: &DecisionsRouteState,
    call: &Call<'_>,
    raw: RequestData,
) -> Result<Advanced, Box<Response>> {
    let preparing = state.preparation.prepare(PreparationInput {
        key: call.key,
        data: &raw,
        request: call.parts,
        route: call.route,
    });
    let prepared = match preparing.await {
        Ok(prepared) => prepared,
        Err(error) => return Err(Box::new(fail(state, call, &raw, None, error).await)),
    };
    let hooking = state.preparation.pre_call_hook(PreCallInput {
        key: call.key,
        data: &prepared.data,
        route: call.route,
    });
    let mut hooked = match hooking.await {
        Ok(hooked) => hooked,
        Err(error) => {
            let logging = Some(prepared.logging.as_ref());
            return Err(Box::new(
                fail(state, call, &prepared.data, logging, error).await,
            ));
        }
    };
    let dispatching = state.dispatch.dispatch(DispatchInput {
        key: call.key,
        data: &mut hooked,
        route: call.route,
        request: call.parts,
        logging: &prepared.logging,
    });
    let answer = dispatching.await?;
    Ok(Advanced {
        prepared,
        hooked,
        answer,
    })
}

// LiteLLM's non-streaming success tail: the status row, the post-call hook's replacement, get_custom_headers, the stripped hidden params and the response-header hook
async fn finish(
    state: &DecisionsRouteState,
    call: &Call<'_>,
    advanced: &mut Advanced,
) -> Result<Response, DecisionsRouteError> {
    state
        .hooks
        .update_request_status(&advanced.prepared.call_id, RequestStatus::Success);
    let rewritten = state
        .hooks
        .post_call_success_hook(SuccessHookInput {
            key: call.key,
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
            key: call.key,
            data: &advanced.hooked,
            response: &body,
            request_headers: &call.parts.headers,
        })
        .await;
    let mut response = (StatusCode::OK, AxumJson(body)).into_response();
    response.headers_mut().extend(headers);
    response.headers_mut().extend(callback);
    Ok(response)
}

fn without_hidden_params(mut body: Json) -> Json {
    if let Json::Object(fields) = &mut body {
        fields.shift_remove("_hidden_params");
    }
    body
}
