use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::response::Response;
use betterlite_db::policy_versions::status;
use betterlite_policy::row_adapter::{PolicyTableSource, PolicyVersionTableSource};

use super::PolicyVersionRoutesState;
use crate::auth::auth_identity::AuthContext;
use crate::policy_version_routes::error::{
    caller_user, database_missing, service_response, validation_response,
};
use crate::policy_version_routes::request::decode_version_status;
use crate::tracing_routes::router::unauthenticated;

pub(super) async fn update_status<Client>(
    State(state): State<PolicyVersionRoutesState<Client>>,
    Path(policy_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response
where
    Client: PolicyTableSource + PolicyVersionTableSource + Send + Sync + 'static,
{
    let Some(context) = caller else {
        return unauthenticated();
    };
    match decode_version_status(&body) {
        Err(error) => validation_response(error),
        Ok(request) => {
            let Some(versions) = state.versions else {
                return database_missing();
            };
            let updated_by = caller_user(&context.0);
            service_response(
                status::update_version_status(
                    &versions,
                    &policy_id,
                    &request.version_status,
                    updated_by.as_deref(),
                )
                .await,
            )
        }
    }
}
