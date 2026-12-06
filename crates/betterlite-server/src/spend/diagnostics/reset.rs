use axum::Json;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::tracing_routes::router::unauthenticated;

use super::error::{caught_failure, prisma_not_initialized};
use super::state::DiagnosticsState;

const RESET_SUCCESS: ResetStatus = ResetStatus {
    message: "Spend for all API Keys and Teams reset successfully",
    status: "success",
};
const REFRESH_SUCCESS: ResetStatus = ResetStatus {
    message: "MonthlyGlobalSpend view refreshed",
    status: "success",
};
const REFRESH_FAILURE: ResetStatus = ResetStatus {
    message: "Failed to refresh materialized view",
    status: "failure",
};

#[derive(Serialize)]
struct ResetStatus {
    message: &'static str,
    status: &'static str,
}

// FastAPI serializes the handler's implicit None as JSON null when the relation is not a materialized view
#[derive(Serialize)]
struct NullResponse;

// keys first, then teams; a failed second write leaves the first one committed, since no transaction wraps them
pub(super) async fn reset_respond(
    State(state): State<DiagnosticsState>,
    identity: Option<Extension<AuthContext>>,
) -> Response {
    if identity.is_none() {
        return unauthenticated();
    }
    let Some(store) = state.store.as_deref() else {
        return prisma_not_initialized();
    };
    if let Err(error) = store.reset_key_spends().await {
        return caught_failure(&error);
    }
    if let Err(error) = store.reset_team_spends().await {
        return caught_failure(&error);
    }
    Json(RESET_SUCCESS).into_response()
}

// only a materialized view is refreshed; a probe error reads as "no view" and answers JSON null
pub(super) async fn refresh_respond(
    State(state): State<DiagnosticsState>,
    identity: Option<Extension<AuthContext>>,
) -> Response {
    if identity.is_none() {
        return unauthenticated();
    }
    let Some(store) = state.store.as_deref() else {
        return prisma_not_initialized();
    };
    let materialized = match store.monthly_global_spend_relkind().await {
        Ok(Some(relkind)) => relkind == "m",
        Ok(None) | Err(_) => false,
    };
    if !materialized {
        return Json(NullResponse).into_response();
    }
    let Some(refresh) = state.refresh.as_deref() else {
        return Json(REFRESH_FAILURE).into_response();
    };
    match refresh.refresh_monthly_global_spend().await {
        Ok(()) => Json(REFRESH_SUCCESS).into_response(),
        Err(error) => {
            tracing::warn!(error = %error, "the monthly global spend view could not be refreshed");
            Json(REFRESH_FAILURE).into_response()
        }
    }
}
