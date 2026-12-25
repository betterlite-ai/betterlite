use axum::extract::{Extension, Path, State};
use axum::response::Response;
use betterlite_db::policy_versions::list;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::PolicyVersionRoutesState;
use crate::policy_version_routes::error::{database_missing, service_response};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

pub(super) async fn list_versions<Client>(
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
    service_response(list::get_versions_by_policy_name(&versions, &policy_name).await)
}
