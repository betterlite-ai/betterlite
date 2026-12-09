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
    DecisionDispatch as _, DecisionPreparation as _, DecisionRoute, DecisionsRouteState,
    DispatchInput, ExceptionInput, PreCallInput, PreparationInput, SharedExceptionHandler as _,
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
            return state
                .exception_handler
                .answer(ExceptionInput {
                    caller,
                    data: &empty,
                    error,
                })
                .await;
        }
    };
    if let Err(error) = body::validate(route, &raw) {
        return state
            .exception_handler
            .answer(ExceptionInput {
                caller,
                data: &raw,
                error,
            })
            .await;
    }
    pipeline(state, caller, route, &parts, raw).await
}

async fn pipeline(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    route: DecisionRoute,
    parts: &Parts,
    raw: RequestData,
) -> Response {
    match advance(state, caller, route, parts, raw).await {
        Ok(response) => (StatusCode::OK, AxumJson(response)).into_response(),
        Err(StageFailure { data, error }) => {
            state
                .exception_handler
                .answer(ExceptionInput {
                    caller,
                    data: &data,
                    error,
                })
                .await
        }
    }
}

// the failure carries a copy of the data the failing stage was given, which is what the failure hook reports
struct StageFailure {
    data: RequestData,
    error: DecisionsRouteError,
}

async fn advance(
    state: &DecisionsRouteState,
    caller: &AuthContext,
    route: DecisionRoute,
    parts: &Parts,
    raw: RequestData,
) -> Result<Json, StageFailure> {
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

async fn stage<Out, Work>(outcome: Work, data: &RequestData) -> Result<Out, StageFailure>
where
    Work: Future<Output = Result<Out, DecisionsRouteError>>,
{
    match outcome.await {
        Ok(next) => Ok(next),
        Err(error) => Err(StageFailure {
            data: data.clone(),
            error,
        }),
    }
}
