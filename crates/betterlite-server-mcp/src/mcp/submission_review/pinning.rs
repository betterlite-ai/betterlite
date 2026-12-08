use std::collections::BTreeMap;

use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use serde::Serialize;

use crate::mcp::management_visibility::user_is_full_admin;
use crate::mcp::server_admin::shared::touched_by;
use betterlite_server_base::auth_context::AuthContext;

use super::shared::{manage, require_database};
use super::{DATABASE_MESSAGE, ReviewError, SubmissionReview};

mod unpin;

pub(crate) use self::unpin::unpin_mcp_server_tools;

pub(super) const PIN_PATH: &str = "/v1/mcp/server/{server_id}/pin";
pub(super) const UNPIN_PATH: &str = "/v1/mcp/server/{server_id}/pin";

const PIN_FUNCTION: &str = "pin_mcp_server_tools";

// the DELETE body the unpin handler builds; the fields carry both values
#[derive(Serialize)]
pub(super) struct UnpinResponse {
    server_id: String,
    status: &'static str,
}

// POST /v1/mcp/server/{server_id}/pin: only PROXY_ADMIN, and the registry must carry the server too
pub(super) async fn pin_mcp_server_tools(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
    Path(server_id): Path<String>,
    request: Parts,
) -> Result<Json<BTreeMap<String, PinnedMCPTool>>, ReviewError> {
    let routes = &state;
    let pinned = manage(routes, caller, PIN_FUNCTION, move |auth| async move {
        pin_tools(routes, &auth, &server_id, &request).await
    })
    .await?;
    Ok(Json(pinned))
}

async fn pin_tools(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    request: &Parts,
) -> Result<BTreeMap<String, PinnedMCPTool>, ReviewError> {
    if !user_is_full_admin(auth) {
        return Err(ReviewError::PinForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    let stored = state
        .store
        .get_mcp_server(server_id)
        .await
        .map_err(ReviewError::Store)?;
    let live = state.view.server_by_id(server_id).await;
    let (Some(_stored), Some(server)) = (stored, live) else {
        return Err(ReviewError::NotFoundInDatabase {
            server_id: server_id.to_owned(),
        });
    };
    let catalog = state
        .catalog
        .fetch_pinnable(&server, request, auth)
        .await
        .map_err(ReviewError::Catalog)?;
    if catalog.is_empty() {
        return Err(ReviewError::EmptyCatalog {
            server_id: server_id.to_owned(),
        });
    }
    store_pinned_tools(state, server_id, Some(&catalog), auth).await?;
    Ok(catalog)
}

// LiteLLM's _store_pinned_tools: the write, then the registry update, then the reload, before any response
async fn store_pinned_tools(
    state: &SubmissionReview,
    server_id: &str,
    pinned: Option<&BTreeMap<String, PinnedMCPTool>>,
    auth: &UserAPIKeyAuth,
) -> Result<(), ReviewError> {
    let updated = state
        .store
        .set_mcp_server_pinned_tools(server_id, pinned, &touched_by(auth))
        .await
        .map_err(ReviewError::Store)?;
    let Some(record) = updated else {
        return Err(ReviewError::NotFoundInDatabase {
            server_id: server_id.to_owned(),
        });
    };
    state
        .mutator
        .update(&record)
        .await
        .map_err(ReviewError::Registry)?;
    state.mutator.reload().await.map_err(ReviewError::Registry)
}

mod tests;
