use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::bindings::{
    MCPServerOAuthClient, MCPServerTable, MCPUserCredentials,
};
use betterlite_db::auxiliary_repository::repository::{PrismaClient, PrismaTableRepository};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::encryption_scan::DbCipher;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_db::table_ops::{DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_QUERY_TIMEOUT};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_regenerate::ports::MasterKeyRotation;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::errors::plain_exception;
use crate::config_override_support::environment::RuntimeEnvironment;
use crate::credentials::rotation::Rotation;
use crate::credentials::rotation::postgres::{MODEL_TRANSACTION_TIMEOUT, PostgresRotationStore};
use crate::credentials::rotation::sink::RedisModelTableInvalidation;
use crate::db_row_decrypt::warnings::Warnings;
use crate::mcp_rotation::tables::{
    McpUserEnvVars, PostgresRotationStore as McpPostgresRotationStore,
};

// B785's _rotate_master_key, reached only from regenerate_key_fn's master branch.
pub(super) struct RotatingMaster<'deps> {
    pub(super) store: Option<&'deps PostgresStore>,
    pub(super) cipher: &'deps Arc<DbCipher>,
    pub(super) environment: &'deps BTreeMap<String, String>,
    pub(super) tasks: &'deps TaskTracker,
}

#[async_trait]
impl MasterKeyRotation for RotatingMaster<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn rotate(
        &self,
        caller: &CreateCaller,
        new_master_key: &SecretString,
    ) -> Result<(), CaughtFailure> {
        let Some(store) = self.store else {
            return Err(plain_exception("DB not connected. prisma_client is None"));
        };
        let availability = Availability::default();
        let client = PrismaClient {
            writer: store,
            reader: store,
            availability: &availability,
        };
        let rotation_store = postgres_rotation_store(client);
        let mcp = mcp_rotation_store(client);
        let invalidate = RedisModelTableInvalidation { redis: None };
        let assertions = PostgresAssertionRows {
            store: store.clone(),
        };
        let secrets = Arc::new(SecretLookup::environment_only());
        let warnings = Arc::new(Warnings::default());
        let mut runtime = RuntimeEnvironment {
            boot: self.environment.clone(),
            overlay: BTreeMap::new(),
        };
        let mut rotation = Rotation {
            store: &rotation_store,
            invalidate: &invalidate,
            mcp: &mcp,
            assertions: &assertions,
            cipher: self.cipher,
            new_master_key,
            secrets: &secrets,
            warnings: &warnings,
            tasks: self.tasks,
            runtime: &mut runtime,
        };
        rotation
            .run(caller.user_id.as_deref())
            .await
            .map_err(|error| plain_exception(&error.to_string()))
    }
}

#[cfg_attr(test, mutants::skip)]
const fn postgres_rotation_store(client: PrismaClient<'_>) -> PostgresRotationStore<'_> {
    PostgresRotationStore {
        client,
        model_timeout: MODEL_TRANSACTION_TIMEOUT,
        acquire_timeout: DEFAULT_ACQUIRE_TIMEOUT,
        query_timeout: DEFAULT_QUERY_TIMEOUT,
    }
}

#[cfg_attr(test, mutants::skip)]
fn mcp_rotation_store(client: PrismaClient<'_>) -> McpPostgresRotationStore<'_> {
    McpPostgresRotationStore {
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
    }
}
