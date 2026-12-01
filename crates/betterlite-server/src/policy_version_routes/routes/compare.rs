use std::collections::BTreeMap;

use axum::extract::{Extension, Query, State};
use axum::response::Response;
use betterlite_db::policy_versions::compare;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::PolicyVersionRoutesState;
use crate::auth::auth_identity::AuthContext;
use crate::policy_version_routes::error::{
    database_missing, service_response, validation_response,
};
use crate::policy_version_routes::request::decode_compare_query;
use crate::tracing_routes::router::unauthenticated;

pub(super) async fn compare_versions<Client>(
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
        return database_missing();
    };
    service_response(compare::compare_versions(&versions, &version_a, &version_b).await)
}
