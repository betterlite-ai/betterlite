mod access;
mod tests;

use crate::{
    app::inference::router_completion::router_completion,
    auth::auth_identity::AuthContext,
    error_body::{denial_response, unauthenticated},
    routes::{
        model_management::{available_models_for_user, error::RouteError},
        with_request_timeout,
    },
    routing::automatic_router_pipeline::{ServerHook, complexity::preview::preview},
    state::{ServerState, shared::shared_stores},
    tracing_routes::router::ValidationIssue,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Extension, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use betterlite_auth::{
    auth_errors::conversion::as_proxy_exception, central_auth_checks::error::CentralChecksError,
    resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_error::envelope::DetailBody;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::{
    auto_router_preview::{
        decision::{self, DecisionError as Error},
        route_probe,
    },
    router_preview_validation::{MAX_BYTES, authorize, error::PreviewError},
};
use betterlite_server_management::model_write_fields::{
    error::{Detail, Rejection},
    teams::{TeamRows, WriterTeamRows},
};
use betterlite_server_management::{
    model_listing::ModelListingError, model_management::error::DependencyError,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::Instant;

const PATH: &str = "/auto_router/test_routing";

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let router = Router::new()
        .route(PATH, post(handle))
        .with_state(Arc::clone(state));
    with_request_timeout(router)
}

async fn handle(
    State(state): State<Arc<ServerState>>,
    auth: Option<Extension<AuthContext>>,
    http: Request,
) -> Response {
    let Some(key) = auth.and_then(|Extension(context)| context.principal.source_key.0) else {
        return unauthenticated();
    };
    match Box::pin(run(&state, &key, http)).await {
        Ok(result) => Json(result).into_response(),
        Err(error) => failure(error),
    }
}

async fn run(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    http: Request,
) -> Result<decision::Response, Error> {
    let (parts, body) = http.into_parts();
    let bytes = to_bytes(body, MAX_BYTES)
        .await
        .map_err(|_source| PreviewError::TooLarge)?;
    let mut request = route_probe(&bytes)?;
    let caller = TeamCaller::try_from(key).map_err(|_source| PreviewError::NoAccess)?;
    let teams = shared_stores(&state.shared).map(|stores| WriterTeamRows { stores });
    let rows = teams.as_ref().map(|source| -> &dyn TeamRows { source });
    let access = authorize(&caller, request.team_id.as_deref(), rows).await?;
    let router = state.shared.router.get().ok_or(Error::Missing)?;
    request.prepare();
    let source = access::Source {
        state,
        router: &router,
        key,
        parts: &parts,
    };
    let actor = Box::pin(source.actor(&mut request, access)).await?;
    let visible =
        available_models_for_user(state, Arc::clone(&router), key, request.team_id.as_deref());
    let completion = router_completion(state).map_err(|_error| PreviewError::Unavailable)?;
    let hook = ServerHook {
        state,
        router: &router,
        caller: Some(&actor),
        eligibility: completion.eligibility.as_ref(),
        surface: Surface::Chat,
        compaction: None,
        model_hop_armed: false,
        deadline: deadline(state)?,
        on_decision: None,
    };
    let run_preview = |kwargs| preview(&hook, &request, kwargs);
    Box::pin(decision::preview(&request, &actor, run_preview, visible)).await
}

fn deadline(state: &ServerState) -> Result<Instant, PreviewError> {
    let seconds = state.config.sections.routing_timeouts.global.seconds;
    let timeout =
        Duration::try_from_secs_f64(seconds).map_err(|_error| PreviewError::Unavailable)?;
    Instant::now()
        .checked_add(timeout)
        .ok_or(PreviewError::Unavailable)
}

fn failure(error: Error) -> Response {
    let (status, detail) = match error {
        Error::EmptyId => {
            let issue = ValidationIssue {
                kind: "string_too_short",
                loc: vec!["body".to_owned(), "saved_model_id".to_owned()],
                msg: "String should have at least 1 character",
            };
            let body = Json(DetailBody { detail: [issue] });
            return (StatusCode::UNPROCESSABLE_ENTITY, body).into_response();
        }
        Error::Invalid(PreviewError::Body(issue)) => return issue.typed(&[]).into_response(),
        Error::Invalid(source) => return reject(source.rejection()),
        Error::Central(CentralChecksError::Failure(failure)) => {
            return denial_response(as_proxy_exception(&failure).exception());
        }
        Error::Central(CentralChecksError::Proxy(source)) => return denial_response(&source),
        Error::Membership(source) => (StatusCode::FORBIDDEN, Detail::Error(source.to_string())),
        Error::Foreign => (StatusCode::FORBIDDEN, Detail::Message(error.to_string())),
        Error::WrongKind => (StatusCode::BAD_REQUEST, Detail::Message(error.to_string())),
        Error::Missing => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Detail::Error(error.to_string()),
        ),
        Error::Listing(source) => return listing_error(*source),
        Error::Worker(_) | Error::Actor(_) | Error::Metadata(_) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Error::NoDecision
        | Error::Config(_)
        | Error::Configuration(_)
        | Error::Messages(_)
        | Error::Routing(_) => (StatusCode::BAD_REQUEST, Detail::Error(error.to_string())),
    };
    reject(Rejection { status, detail })
}

fn reject(refusal: Rejection) -> Response {
    match refusal.detail {
        Detail::Message(detail) => (refusal.status, Json(DetailBody { detail })).into_response(),
        Detail::Error(message) => {
            let detail = BTreeMap::from([("error", message)]);
            (refusal.status, Json(DetailBody { detail })).into_response()
        }
        Detail::Proxy(exception) => denial_response(&exception),
    }
}

fn listing_error(source: DependencyError) -> Response {
    let DependencyError::Listing(error @ ModelListingError::TeamNotFound(team)) = &source else {
        return RouteError::Dependency(source).into_response();
    };
    let detail = Detail::Error(format!(
        "Team doesn't exist in db. Team={}. Create team via `/team/new` call.",
        team.team_id
    ));
    let status = error.status();
    reject(Rejection { status, detail })
}
