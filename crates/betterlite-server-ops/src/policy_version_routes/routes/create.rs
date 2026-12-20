use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::response::Response;
use betterlite_db::policy_versions::create;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::PolicyVersionRoutesState;
use crate::policy_version_routes::error::{
    caller_user, database_missing, service_response, validation_response,
};
use crate::policy_version_routes::request::decode_version_create;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

pub(super) async fn create_version<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_name): Path<String>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    let Some(context) = caller else {
        return unauthenticated();
    };
    let request = match decode_version_create(&body) {
        Ok(request) => request,
        Err(error) => return validation_response(error),
    };
    let Some(versions) = state.versions else {
        return database_missing();
    };
    let created_by = caller_user(&context.0);
    service_response(
        create::create_new_version(
            &versions,
            &policy_name,
            request.source_policy_id.as_deref(),
            created_by.as_deref(),
        )
        .await,
    )
}
