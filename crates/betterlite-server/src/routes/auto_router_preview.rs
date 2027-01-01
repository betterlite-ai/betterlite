mod access;
mod tests;

use crate::{
    app::inference::router_completion::router_completion,
    auth::auth_identity::AuthContext,
    error_body::{denial_response, unauthenticated},
    routes::with_request_timeout,
    routing::automatic_router_pipeline::ServerHook,
    state::{ServerState, shared::shared_stores},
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
use betterlite_error::{envelope::DetailBody, proxy_error_types::common::CommonProxyErrors};
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::{
    auto_router_preview::{
        decision::{self, DecisionError},
        route_probe,
        saved::SavedError,
    },
    router_preview_validation::{MAX_BYTES, authorize, error::PreviewError},
};
use betterlite_server_management::model_write_fields::{
    error::{Detail, Rejection},
    teams::{TeamRows, WriterTeamRows},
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
        Err(error) => error.into_response(),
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
        state.available_models_for_user(Arc::clone(&router), key, request.team_id.as_deref());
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
    Ok(Box::pin(request.preview(&actor, |kwargs| hook.preview(&request, kwargs), visible)).await?)
}

fn deadline(state: &ServerState) -> Result<Instant, PreviewError> {
    let seconds = state.config.sections.routing_timeouts.global.seconds;
    let timeout =
        Duration::try_from_secs_f64(seconds).map_err(|_error| PreviewError::Unavailable)?;
    Instant::now()
        .checked_add(timeout)
        .ok_or(PreviewError::Unavailable)
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Access(#[from] PreviewError),
    #[error(transparent)]
    Saved(#[from] SavedError),
    #[error(transparent)]
    Decision(#[from] DecisionError),
    #[error(transparent)]
    Central(#[from] CentralChecksError),
    #[error("{}", CommonProxyErrors::NoLlmRouter.as_str())]
    Missing,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let refusal = match self {
            Self::Access(PreviewError::Body(issue)) => return issue.typed(&[]).into_response(),
            Self::Access(error) => error.rejection(),
            Self::Saved(error) => error.rejection(),
            Self::Missing => Rejection {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: Detail::Error(self.to_string()),
            },
            Self::Decision(
                DecisionError::Listing(_)
                | DecisionError::Actor(_)
                | DecisionError::Metadata(_)
                | DecisionError::Worker(_),
            ) => Rejection {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: Detail::Message("Internal Server Error".to_owned()),
            },
            Self::Decision(error) => Rejection {
                status: StatusCode::BAD_REQUEST,
                detail: Detail::Error(error.to_string()),
            },
            Self::Central(CentralChecksError::Failure(failure)) => {
                return denial_response(as_proxy_exception(&failure).exception());
            }
            Self::Central(CentralChecksError::Proxy(exception)) => {
                return denial_response(&exception);
            }
        };
        reject(refusal)
    }
}

fn reject(refusal: Rejection) -> Response {
    match refusal.detail {
        Detail::Message(detail) => (refusal.status, Json(DetailBody { detail })).into_response(),
        Detail::Error(message) => (
            refusal.status,
            Json(DetailBody {
                detail: BTreeMap::from([("error", message)]),
            }),
        )
            .into_response(),
        Detail::Proxy(exception) => denial_response(&exception),
    }
}
