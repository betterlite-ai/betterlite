use std::future::Future;

use axum::Json as AxumJson;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

use super::body;
use super::error::DecisionsRouteError;
use super::state::{
    DecisionRoute, DecisionsRouteState, DispatchInput, ExceptionInput, PreCallInput,
    PreparationInput,
};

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
    match advance(state, caller, route, &parts, raw).await {
        Ok(response) => (StatusCode::OK, AxumJson(response)).into_response(),
        Err(failure) => {
            let StageFailure { data, error } = *failure;
            fail(state, caller, &data, error).await
        }
    }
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
) -> Result<Json, Box<StageFailure>> {
    let prepared = stage(
        state.preparation.prepare(PreparationInput {
            caller,
            data: &raw,
            path: parts.uri.path(),
            headers: &parts.headers,
        }),
        &raw,
    )
    .await?;
    let hooked = stage(
        state.preparation.pre_call_hook(PreCallInput {
            caller,
            data: &prepared,
            route,
        }),
        &prepared,
    )
    .await?;
    stage(
        state.dispatch.dispatch(DispatchInput {
            caller,
            data: &hooked,
            route,
        }),
        &hooked,
    )
    .await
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
