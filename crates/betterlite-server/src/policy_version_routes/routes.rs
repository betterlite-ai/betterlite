use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{delete, get, post, put};
use betterlite_db::policy_versions::PolicyVersions;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::error::{
    DATABASE_NOT_CONNECTED, caller_user, compare_failure_status, create_failure_status, detail,
    update_failure_status, validation_response,
};
use super::request::{decode_compare_query, decode_version_create, decode_version_status};
use crate::auth::auth_identity::AuthContext;
use crate::tracing_routes::router::unauthenticated;

#[derive(Clone)]
pub struct PolicyVersionRoutesState<Client> {
    versions: Option<PolicyVersions<Client>>,
}

impl<Client> PolicyVersionRoutesState<Client> {
    #[must_use]
    pub fn new(versions: Option<PolicyVersions<Client>>) -> Self {
        Self { versions }
    }
}

pub fn routes<Client>(state: PolicyVersionRoutesState<Client>) -> Router
where
    Client: PolicyTableSource + PolicyVersionTableSource + Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/policies/name/{policy_name}/versions",
            get(list_versions::<Client>).post(create_version::<Client>),
        )
        .route("/policies/{policy_id}/status", put(update_status::<Client>))
        .route("/policies/compare", get(compare_versions::<Client>))
        .route(
            "/policies/name/{policy_name}/all-versions",
            delete(delete_versions::<Client>),
        )
        .with_state(state)
}

async fn list_versions<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_name): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    // The auth layer refuses a missing key before this route; the guard keeps it safe on its own.
    if caller.is_none() {
        return unauthenticated();
    }
    let Some(versions) = state.versions else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from(DATABASE_NOT_CONNECTED),
        );
    };
    match versions.get_versions_by_policy_name(&policy_name).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => detail(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn create_version<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_name): Path<String>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    let Some(caller) = caller else {
        return unauthenticated();
    };
    let request = match decode_version_create(&body) {
        Ok(request) => request,
        Err(error) => return validation_response(error),
    };
    let Some(versions) = state.versions else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from(DATABASE_NOT_CONNECTED),
        );
    };
    let created_by = caller_user(&caller.0);
    match versions
        .create_new_version(
            &policy_name,
            request.source_policy_id.as_deref(),
            created_by.as_deref(),
        )
        .await
    {
        Ok(created) => (StatusCode::OK, Json(created)).into_response(),
        Err(error) => {
            let status = create_failure_status(&error);
            detail(status, error.to_string())
        }
    }
}

async fn update_status<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    let Some(caller) = caller else {
        return unauthenticated();
    };
    let request = match decode_version_status(&body) {
        Ok(request) => request,
        Err(error) => return validation_response(error),
    };
    let Some(versions) = state.versions else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from(DATABASE_NOT_CONNECTED),
        );
    };
    let updated_by = caller_user(&caller.0);
    match versions
        .update_version_status(&policy_id, &request.version_status, updated_by.as_deref())
        .await
    {
        Ok(updated) => (StatusCode::OK, Json(updated)).into_response(),
        Err(error) => {
            let status = update_failure_status(&error);
            detail(status, error.to_string())
        }
    }
}

async fn compare_versions<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Query(query): Query<BTreeMap<String, String>>,
    caller: Option<Extension<AuthContext>>,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    if caller.is_none() {
        return unauthenticated();
    }
    let (version_a, version_b) = match decode_compare_query(&query) {
        Ok(versions) => versions,
        Err(error) => return validation_response(error),
    };
    let Some(versions) = state.versions else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from(DATABASE_NOT_CONNECTED),
        );
    };
    match versions.compare_versions(&version_a, &version_b).await {
        Ok(response) => (StatusCode::OK, Json(response)).into_response(),
        Err(error) => {
            let status = compare_failure_status(&error);
            detail(status, error.to_string())
        }
    }
}

async fn delete_versions<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_name): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    if caller.is_none() {
        return unauthenticated();
    }
    let Some(versions) = state.versions else {
        return detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from(DATABASE_NOT_CONNECTED),
        );
    };
    match versions.delete_all_versions(&policy_name).await {
        Ok(deletion) => (StatusCode::OK, Json(deletion)).into_response(),
        Err(error) => detail(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}
