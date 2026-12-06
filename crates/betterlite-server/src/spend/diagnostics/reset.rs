use std::future::{Future, ready};
use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::tracing_routes::router::unauthenticated;

use super::error::{caught_failure, prisma_not_initialized};
use super::state::DiagnosticsState;
use super::store::DiagnosticsStore;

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

// the maintenance routes answer 401 for an unknown caller, then again when the server has no database
pub(super) struct AuthorizedStore(Arc<dyn DiagnosticsStore>);

impl FromRequestParts<DiagnosticsState> for AuthorizedStore {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        state: &DiagnosticsState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let result = match (parts.extensions.get::<AuthContext>(), state.store.as_ref()) {
            (None, _) => Err(unauthenticated()),
            (Some(_), None) => Err(prisma_not_initialized()),
            (Some(_), Some(store)) => Ok(Self(Arc::clone(store))),
        };
        ready(result)
    }
}

// keys first, then teams; a failed second write leaves the first one committed, since no transaction wraps them
pub(super) async fn reset_respond(AuthorizedStore(store): AuthorizedStore) -> Response {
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
    AuthorizedStore(store): AuthorizedStore,
) -> Response {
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
