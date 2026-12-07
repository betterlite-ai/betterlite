use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_management::team_request_contracts::membership::TeamMemberInfoResponse;
use betterlite_server_management::team_state::available::{
    AvailableTeamsRequest, TeamsSetting, list_available_teams,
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

// GET /team/{team_id}/members/me: the wrapper runs after the path is read and the body is empty
pub(crate) async fn member_me(
    State(routes): State<TeamStateRoutes>,
    Path(team_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<TeamMemberInfoResponse>, TeamStateError> {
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
    Ok(Json(response))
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

// GET /team/available: the configured list filtered by the caller's teams, with no wrapper
pub(crate) async fn available_teams(
    State(routes): State<TeamStateRoutes>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<LiteLLMTeamTable>>, TeamStateError> {
    let user_id = match caller
        .as_ref()
        .and_then(|extension| extension.0.principal.source_key.0.as_ref())
    {
        Some(key) => Caller::from_auth(key)?.user_id,
        None => None,
    };
    let configured = match &routes.available_teams {
        AvailableTeams::Absent => TeamsSetting::Absent,
        AvailableTeams::Configured(teams) => TeamsSetting::Configured(teams),
        AvailableTeams::Invalid(message) => TeamsSetting::Invalid(message),
    };
    let request = AvailableTeamsRequest {
        available_teams: configured,
        caller_user_id: user_id.as_deref(),
    };
    let teams = list_available_teams(routes.live.as_ref(), request).await?;
    Ok(Json(teams))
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
