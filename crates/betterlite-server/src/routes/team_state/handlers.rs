use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use betterlite_server_management::team_state::available::{
    AvailableTeamsRequest, list_available_teams,
};
use betterlite_server_management::team_state::block::set_block as write_block;
use betterlite_server_management::team_state::caller::Caller;
use betterlite_server_management::team_state::error::TeamStateError;
use betterlite_server_management::team_state::member_me::{
    MemberMeRequest, member_me as read_own_membership,
};
use betterlite_server_management::team_state::request::BlockTeamRequest;
use betterlite_server_management::team_state::response::TeamBlockResponse;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::data::ManagementData;
use crate::search_tool_routes::body::{BodyError, decode_body};

use super::{TeamStateRoutes, manage};

// GET /team/{team_id}/members/me and GET /team/available: the path capture picks the read, and only members/me runs through the wrapper
pub(crate) async fn team_state_get(
    State(routes): State<TeamStateRoutes>,
    caller: Option<Extension<AuthContext>>,
    path: Option<Path<String>>,
) -> Result<Response, TeamStateError> {
    match path {
        Some(Path(team_id)) => {
            let identity = caller_identity(caller.as_ref())?;
            let live = Arc::clone(&routes.live);
            let response = Box::pin(manage(
                caller,
                "team_member_me",
                None,
                move |_auth| async move {
                    read_own_membership(
                        live.as_ref(),
                        MemberMeRequest {
                            team_id: &team_id,
                            caller_user_id: identity.user_id.as_deref(),
                            caller_user_email: identity.user_email.as_deref(),
                        },
                    )
                    .await
                },
            ))
            .await?;
            Ok(Json(response).into_response())
        }
        None => {
            let user_id = caller_identity(caller.as_ref())?.user_id;
            let request = AvailableTeamsRequest {
                available_teams: &routes.available_teams,
                caller_user_id: user_id.as_deref(),
            };
            let teams = list_available_teams(routes.live.as_ref(), request).await?;
            Ok(Json(teams).into_response())
        }
    }
}

// POST /team/block and /team/unblock: the path picks the value LiteLLM writes
pub(crate) async fn set_block(
    State(routes): State<TeamStateRoutes>,
    uri: Uri,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<TeamBlockResponse>, HandlerError> {
    let blocked = !uri.path().ends_with("/unblock");
    let payload = decode_body::<BlockTeamRequest>(&body)?;
    let target = payload.team_id.clone();
    let data = ManagementData::UpdateTeam(&target);
    let live = Arc::clone(&routes.live);
    let function_name = if blocked {
        "block_team"
    } else {
        "unblock_team"
    };
    let response =
        Box::pin(manage(
            caller,
            function_name,
            Some(&data),
            move |auth| async move {
                write_block(live.as_ref(), &auth, &payload.team_id, blocked).await
            },
        ))
        .await?;
    Ok(Json(response))
}

// The UserAPIKeyAuth projection these handlers read: the caller's user_id and user_email
pub(crate) fn caller_identity(
    caller: Option<&Extension<AuthContext>>,
) -> Result<Caller, TeamStateError> {
    caller
        .and_then(|extension| extension.0.principal.source_key.0.as_ref())
        .map_or_else(|| Ok(Caller::default()), Caller::from_auth)
}

// FastAPI's request validation and LiteLLM's HTTPException share one response path
#[derive(Debug)]
pub(crate) enum HandlerError {
    Validation(BodyError),
    State(TeamStateError),
}

impl From<BodyError> for HandlerError {
    fn from(error: BodyError) -> Self {
        Self::Validation(error)
    }
}

impl From<TeamStateError> for HandlerError {
    fn from(error: TeamStateError) -> Self {
        Self::State(error)
    }
}

impl IntoResponse for HandlerError {
    fn into_response(self) -> Response {
        match self {
            Self::Validation(error) => error.into_response(),
            Self::State(error) => error.into_response(),
        }
    }
}
