use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::model_block::caller::Caller;
use betterlite_server_management::model_block::error::BlockFailure;
use betterlite_server_management::model_block::reload::PodReload;
use betterlite_server_management::model_block::request::BlockModelRequest;
use betterlite_server_management::model_block::response::{UpdatedRow, failure};
use betterlite_server_management::model_block::service::{
    BlockedState, Dependencies, set_model_blocked_status,
};
use betterlite_server_management::model_block::store::RepositoryStore;
use chrono::Utc;

use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

#[derive(Clone)]
struct ModelBlockState {
    database: Option<Arc<PostgresStore>>,
    store_model_in_db: bool,
    config_model_ids: Arc<[String]>,
    environment: Option<String>,
    cipher: CipherSettings,
}

// POST /model/block and POST /model/unblock, filled by B1214; the oracle cases exercise both through the server
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let route_state = ModelBlockState {
        database: cli_writer_store(state),
        store_model_in_db: state
            .shared
            .environment
            .get("STORE_MODEL_IN_DB")
            .and_then(|value| text_to_bool(value))
            == Some(true),
        config_model_ids: Arc::from(config_model_ids(state)),
        environment: state.shared.environment.get("LITELLM_ENVIRONMENT").cloned(),
        cipher: state.config.general_settings.cipher.clone(),
    };
    Router::new()
        .route(
            "/model/block",
            post(block_or_unblock).layer(Extension(BlockedState::Blocked)),
        )
        .route(
            "/model/unblock",
            post(block_or_unblock).layer(Extension(BlockedState::Unblocked)),
        )
        .with_state(route_state)
}

// LlmRouter.get_deployment(model_id=...) only matches deployments that exist, config ones included
#[cfg_attr(test, mutants::skip)]
fn config_model_ids(state: &Arc<ServerState>) -> Vec<String> {
    state
        .executor
        .deployments
        .iter()
        .map(|deployment| deployment.model_id.clone())
        .collect()
}

// _set_model_blocked_status over the CLI writer's model table and this pod's clear_cache
#[cfg_attr(test, mutants::skip)]
async fn block_or_unblock(
    State(state): State<ModelBlockState>,
    Extension(blocked): Extension<BlockedState>,
    auth: Option<Extension<AuthContext>>,
    Json(request): Json<BlockModelRequest>,
) -> Response {
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let Some(store) = state.database.as_deref() else {
        return failure(BlockFailure::DatabaseNotConnected);
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    let repository = ModelRepository::new(
        Some(client),
        redis_config_change_publisher::<TableError>(None),
        None,
        cipher(&state.cipher),
    );
    let row_store = RepositoryStore::from(&repository);
    let mut reload = PodReload::new(&repository);
    let principal = &context.principal;
    let caller = Caller {
        user_id: principal.user.as_ref().map(|user| user.id.as_str()),
        is_proxy_admin: principal.roles.contains(&Role::PlatformAdmin),
    };
    let dependencies = Dependencies {
        store: &row_store,
        store_model_in_db: state.store_model_in_db,
        config_model_ids: state.config_model_ids.as_ref(),
        catalog: None,
        environment: state.environment.as_deref(),
        now: Utc::now(),
    };
    match set_model_blocked_status(&request, &caller, blocked, &dependencies, &mut reload).await {
        Ok(row) => UpdatedRow::from(row).into_response(),
        Err(error) => failure(error),
    }
}

// ModelRepository::new takes the cipher by value while cache_settings_read::stored_cipher hands out an Arc
#[cfg_attr(test, mutants::skip)]
fn cipher(settings: &CipherSettings) -> DbCipher {
    DbCipher {
        settings: settings.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// The route-match gate answers before this router, so both paths must be in its table
#[cfg(test)]
mod tests {
    use crate::auth::route_match::admit;

    #[test]
    fn model_block_paths_admitted() {
        for route in ["/model/block", "/model/unblock"] {
            admit(route, "POST").unwrap();
        }
    }
}
