use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::team_request_contracts::membership::TeamMemberInfoResponse;
use betterlite_server_management::team_request_contracts::metadata::TeamMetadataSchemaResponse;
use betterlite_server_management::team_state::available::{
    AvailableTeamsRequest, list_available_teams,
};
use betterlite_server_management::team_state::block::{block_team, unblock_team};
use betterlite_server_management::team_state::caller::Caller;
use betterlite_server_management::team_state::error::TeamStateError;
use betterlite_server_management::team_state::member_me::{
    MemberMeRequest, member_me as read_own_membership,
};
use betterlite_server_management::team_state::metadata::metadata_schema as read_metadata_schema;
use betterlite_server_management::team_state::request::BlockTeamRequest;
use betterlite_server_management::team_state::response::TeamBlockResponse;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::data::ManagementData;
use crate::search_tool_routes::body::{BodyError, decode_body};

use super::{TeamStateRoutes, manage};

// GET /team/{team_id}/members/me: the wrapper runs after the path is read and the body is empty
pub(crate) async fn member_me(
    State(routes): State<TeamStateRoutes>,
    Path(team_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<TeamMemberInfoResponse>, TeamStateError> {
    let identity = caller_identity(&caller)?;
    let live = Arc::clone(&routes.live);
    let response = manage(caller, "team_member_me", None, move |_auth| async move {
        read_own_membership(
            live.as_ref(),
            MemberMeRequest {
                team_id: &team_id,
                caller_user_id: identity.user_id.as_deref(),
                caller_user_email: identity.user_email.as_deref(),
            },
        )
        .await
    })
    .await?;
    Ok(Json(response))
}

// POST /team/block: FastAPI validates the body before the wrapper runs
pub(crate) async fn block(
    State(routes): State<TeamStateRoutes>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<TeamBlockResponse>, HandlerError> {
    let payload = decode_body::<BlockTeamRequest>(&body)?;
    let target = payload.team_id.clone();
    let data = ManagementData::UpdateTeam(&target);
    let live = Arc::clone(&routes.live);
    let response = manage(caller, "block_team", Some(&data), move |auth| async move {
        block_team(live.as_ref(), &auth, &payload.team_id).await
    })
    .await?;
    Ok(Json(response))
}

// POST /team/unblock: the same checks as block, writing blocked=false
pub(crate) async fn unblock(
    State(routes): State<TeamStateRoutes>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<TeamBlockResponse>, HandlerError> {
    let payload = decode_body::<BlockTeamRequest>(&body)?;
    let target = payload.team_id.clone();
    let data = ManagementData::UpdateTeam(&target);
    let live = Arc::clone(&routes.live);
    let response = manage(caller, "unblock_team", Some(&data), move |auth| async move {
        unblock_team(live.as_ref(), &auth, &payload.team_id).await
    })
    .await?;
    Ok(Json(response))
}

// GET /team/metadata_schema: advisory data with authentication but no target lookup and no wrapper
pub(crate) async fn metadata_schema(
    State(routes): State<TeamStateRoutes>,
) -> Json<TeamMetadataSchemaResponse> {
    Json(read_metadata_schema(&routes.metadata))
}

// GET /team/available: the configured list filtered by the caller's teams, with no wrapper
pub(crate) async fn available_teams(
    State(routes): State<TeamStateRoutes>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<LiteLLMTeamTable>>, TeamStateError> {
    let identity = caller_identity(&caller)?;
    let teams = list_available_teams(
        routes.live.as_ref(),
        AvailableTeamsRequest {
            available_teams: routes.available_teams.as_deref(),
            caller_user_id: identity.user_id.as_deref(),
        },
    )
    .await?;
    Ok(Json(teams))
}

// The UserAPIKeyAuth projection these handlers read: the caller's user_id and user_email
fn caller_identity(
    caller: &Option<Extension<AuthContext>>,
) -> Result<Caller, TeamStateError> {
    match caller
        .as_ref()
        .and_then(|extension| extension.0.principal.source_key.0.as_ref())
    {
        Some(key) => Caller::from_auth(key),
        None => Ok(Caller::default()),
    }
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
