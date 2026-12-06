use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::team_state::error::{self, TeamStateError};
use crate::team_state::ports::BlockStore;
use crate::team_state::response::TeamBlockResponse;

// team_endpoints.py block_team: no database is a plain Exception, then the row, the access check and the write
pub async fn block_team<Store>(
    store: &Store,
    caller: &UserAPIKeyAuth,
    team_id: &str,
) -> Result<TeamBlockResponse, TeamStateError>
where
    Store: BlockStore + ?Sized,
{
    set_block(store, caller, team_id, true).await
}

// team_endpoints.py unblock_team: the same checks, writing blocked=False
pub async fn unblock_team<Store>(
    store: &Store,
    caller: &UserAPIKeyAuth,
    team_id: &str,
) -> Result<TeamBlockResponse, TeamStateError>
where
    Store: BlockStore + ?Sized,
{
    set_block(store, caller, team_id, false).await
}

async fn set_block<Store>(
    store: &Store,
    caller: &UserAPIKeyAuth,
    team_id: &str,
    blocked: bool,
) -> Result<TeamBlockResponse, TeamStateError>
where
    Store: BlockStore + ?Sized,
{
    if !store.connected() {
        return Err(TeamStateError::internal());
    }
    let Some(team) = store
        .record(team_id)
        .await
        .map_err(|()| TeamStateError::internal())?
    else {
        return Err(TeamStateError::detail_error(
            StatusCode::NOT_FOUND,
            error::team_not_found_for_block(team_id),
        ));
    };
    let allowed = store
        .allowed(caller, &team.fields.base)
        .await
        .map_err(|()| TeamStateError::internal())?;
    if !allowed {
        return Err(TeamStateError::detail_text(
            StatusCode::FORBIDDEN,
            error::ACCESS_DENIED.to_owned(),
        ));
    }
    let record = store
        .set_blocked(team_id, blocked)
        .await
        .map_err(|()| TeamStateError::internal())?;
    let Some(record) = record else {
        return Err(TeamStateError::internal());
    };
    Ok(TeamBlockResponse::from(record))
}
