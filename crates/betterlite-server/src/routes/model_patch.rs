use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::patch;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::callbacks::AuditTaskSpawner;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::model_patch::error::{db_not_connected, unexpected};
use betterlite_server_management::model_patch::request::{PatchRequest, decode};
use betterlite_server_management::model_patch::response::{UpdatedRow, failure};

use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match::member_write::Submission;
use crate::caller_identity::audit_identity;
use crate::credentials::registry::CredentialRegistry;
use crate::db_row_decrypt::credentials::credential_list;
use crate::error_body::unauthenticated;
use crate::routes::model_create::{DenyAllOrgRoles, caller_of};
use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod audit;
mod policy;
mod ports;
mod stores;
mod tests;

use self::ports::Ports;

const MODEL_UPDATE_PATH: &str = "/model/{model_id}/update";

// Everything one PATCH reads besides the request: the routed stores, the resolved storage flag and the stores the policies look in.
struct ModelPatchState {
    server: Arc<ServerState>,
    database: Option<RoutedStores>,
    access: Arc<TeamAccess>,
    registry: Arc<CredentialRegistry>,
    audit: Option<Arc<AuditEventSink>>,
    audit_spawner: Arc<dyn AuditTaskSpawner>,
    cipher: CipherSettings,
    store_model_in_db: bool,
    config_model_ids: Arc<[String]>,
    environment: Option<String>,
}

// PATCH /model/{model_id}/update, registered through the B052 middleware; the oracle cases exercise it through the server
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(MODEL_UPDATE_PATH, patch(patch_model))
        .with_state(route_state(state))
}

#[cfg_attr(test, mutants::skip)]
fn route_state(state: &Arc<ServerState>) -> Arc<ModelPatchState> {
    let users = state.auth_key_validation.user_lookup(state, None);
    let access = Arc::new(users.map_or_else(
        || TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        },
        TeamAccess::from,
    ));
    let stores = routed_stores(state);
    let parts = &state.audit_sink.parts;
    let audit = stores.as_ref().map(|_routed| Arc::clone(&parts.sink));
    let registry = CredentialRegistry::default();
    registry.upsert_credentials(credential_list(&state.config));
    let ids: Vec<String> = state
        .executor
        .deployments
        .iter()
        .map(|deployment| deployment.model_id.clone())
        .collect();
    Arc::new(ModelPatchState {
        server: Arc::clone(state),
        database: stores,
        access,
        registry: Arc::new(registry),
        audit,
        audit_spawner: Arc::clone(&parts.spawner),
        cipher: state.config.general_settings.cipher.clone(),
        store_model_in_db: state.config.sections.model_patch.store_model_in_db,
        config_model_ids: Arc::from(ids),
        environment: state.shared.environment.get("LITELLM_ENVIRONMENT").cloned(),
    })
}

#[cfg_attr(test, mutants::skip)]
async fn patch_model(
    State(state): State<Arc<ModelPatchState>>,
    auth: Option<Extension<AuthContext>>,
    Path(model_id): Path<String>,
    body: Bytes,
) -> Response {
    // FastAPI authenticates before it validates the path or the body
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let request = match decode(&body) {
        Ok(request) => request,
        Err(issue) => return issue.into_response(),
    };
    run(&state, &context, &model_id, &request, &body).await
}

// patch_model's first gate answers before any store is built, as it does in LiteLLM.
#[cfg_attr(test, mutants::skip)]
async fn run(
    state: &ModelPatchState,
    context: &AuthContext,
    model_id: &str,
    request: &PatchRequest,
    body: &[u8],
) -> Response {
    let Some(database) = state.database.as_ref() else {
        return failure(db_not_connected());
    };
    let caller = match caller_of(context) {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let identity = match audit_identity(&context.principal) {
        Ok(identity) => identity,
        Err(error) => return failure(unexpected(&error)),
    };
    let submission = context
        .principal
        .source_key
        .0
        .as_ref()
        .map(|actor| Submission { actor, body });
    let ports = Ports::new(state, database, identity, submission);
    match ports.patch(state, &caller, model_id, request).await {
        Ok(row) => UpdatedRow::from(row.dump).into_response(),
        Err(error) => failure(error),
    }
}
