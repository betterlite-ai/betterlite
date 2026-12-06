use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use axum::Router;
use betterlite_db::auxiliary_repository::bindings::{
    MCPServerOAuthClient, MCPServerTable, MCPUserCredentials,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, PrismaTableRepository};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::encryption_scan::DbCipher;
use betterlite_db::encryption_scan::report::MigrationReport;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_db::table_ops::{DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_QUERY_TIMEOUT};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::master_key_rotation::route;
use betterlite_server_management::master_key_rotation::service::MigrationService;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::cache_settings_read::route::stored_cipher;
use crate::config_override_support::environment::RuntimeEnvironment;
use crate::credentials::migration::callback::CallbackVars;
use crate::credentials::migration::covered::StoredRotation;
use crate::credentials::migration::error::MigrationError;
use crate::credentials::migration::postgres::{
    MigrationDeadlines, MigrationStoreError, PostgresMigrationStore,
};
use crate::credentials::migration::service::{Migration, check_encryption};
use crate::credentials::rotation::error::RotationError;
use crate::credentials::rotation::postgres::{
    MODEL_TRANSACTION_TIMEOUT, PostgresRotationStore, StoreError,
};
use crate::credentials::rotation::sink::RedisModelTableInvalidation;
use crate::db_row_decrypt::warnings::Warnings;
use crate::mcp_rotation::tables::{
    McpUserEnvVars, PostgresRotationStore as McpPostgresRotationStore,
};
use crate::state::ServerState;

type RotationFailure = MigrationError<MigrationStoreError, RotationError<StoreError, Infallible>>;

// B1100 mounts this router; without a writer store the route answers LiteLLM's db-not-connected 500.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let service = store.map(|writer| Arc::new(MasterKeyService::new(state, writer)));
    route::routes(service)
}

struct MasterKeyService {
    store: Arc<PostgresStore>,
    cipher: Arc<DbCipher>,
    environment: BTreeMap<String, String>,
    availability: Availability,
    secrets: Arc<SecretLookup>,
    warnings: Arc<Warnings>,
    tasks: TaskTracker,
}

impl MasterKeyService {
    #[cfg_attr(test, mutants::skip)]
    fn new(state: &Arc<ServerState>, store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            cipher: stored_cipher(state.config.general_settings.cipher.clone()),
            environment: state.shared.environment.clone(),
            availability: Availability::default(),
            secrets: Arc::new(SecretLookup::environment_only()),
            warnings: Arc::new(Warnings::default()),
            tasks: TaskTracker::new(),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        }
    }
}

impl MigrationService for MasterKeyService {
    type Error = RotationFailure;

    #[cfg_attr(test, mutants::skip)]
    fn migrate(
        &self,
        dry_run: bool,
        actor: Option<&str>,
    ) -> impl Future<Output = Result<MigrationReport, RotationFailure>> + Send {
        async move {
            let client = self.client();
            let store = PostgresMigrationStore {
                client,
                deadlines: MigrationDeadlines::default(),
            };
            let rotation_store = PostgresRotationStore {
                client,
                model_timeout: MODEL_TRANSACTION_TIMEOUT,
                acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
                query_timeout: DEFAULT_QUERY_TIMEOUT,
            };
            let mcp = McpPostgresRotationStore {
                servers: PrismaTableRepository::new(
                    Some(client),
                    redis_config_change_publisher(None),
                    MCPServerTable,
                ),
                oauth_clients: PrismaTableRepository::new(
                    Some(client),
                    redis_config_change_publisher(None),
                    MCPServerOAuthClient,
                ),
                user_credentials: PrismaTableRepository::new(
                    Some(client),
                    redis_config_change_publisher(None),
                    MCPUserCredentials,
                ),
                user_env_vars: PrismaTableRepository::new(
                    Some(client),
                    redis_config_change_publisher(None),
                    McpUserEnvVars,
                ),
            };
            let invalidate = RedisModelTableInvalidation { redis: None };
            let assertions = PostgresAssertionRows {
                store: self.store.as_ref().clone(),
            };
            let mut runtime = RuntimeEnvironment {
                boot: self.environment.clone(),
                overlay: BTreeMap::new(),
            };
            let mut rotation = StoredRotation {
                store: &rotation_store,
                invalidate: &invalidate,
                mcp: &mcp,
                assertions: &assertions,
                cipher: &self.cipher,
                secrets: &self.secrets,
                warnings: &self.warnings,
                tasks: &self.tasks,
                runtime: &mut runtime,
            };
            let mut migration = Migration {
                store: &store,
                rotation: &mut rotation,
                cipher: self.cipher.as_ref(),
                transform: CallbackVars,
                actor,
                dry_run,
            };
            migration.run().await
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn check(&self) -> impl Future<Output = Result<MigrationReport, RotationFailure>> + Send {
        async move {
            let store = PostgresMigrationStore {
                client: self.client(),
                deadlines: MigrationDeadlines::default(),
            };
            check_encryption(&store, self.cipher.as_ref())
                .await
                .map_err(MigrationError::Store)
        }
    }
}
