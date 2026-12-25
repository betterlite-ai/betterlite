use axum::extract::{Extension, Path, State};
use axum::response::Response;
use betterlite_db::policy_versions::delete;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::PolicyVersionRoutesState;
use crate::policy_version_routes::error::{database_missing, service_response};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

pub(super) async fn delete_versions<Client>(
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
        return database_missing();
    };
    service_response(delete::delete_all_versions(&versions, &policy_name).await)
}
