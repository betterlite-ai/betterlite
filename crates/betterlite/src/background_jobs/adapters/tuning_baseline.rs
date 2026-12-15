use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::postgres_store::errors::{DbError, backend, is_unique_violation};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::{DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_QUERY_TIMEOUT, TableOpsError};
use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::lists::config_deployments;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use deadpool_postgres::Object as PooledClient;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

mod decrypt;

use super::super::ports::TuningGate;
use crate::db_config_overlay::environ::Workers;
use crate::db_config_overlay::state::OverlayState;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::error::StartupCheckError;
use crate::startup_checks::tuning::Deployment;
use crate::startup_checks::tuning_baseline::{
    BaselineWriteError, TuningBaselineStore, enforce_tuning_baseline,
};

const FIND_BASELINE_SQL: &str =
    "SELECT \"param_value\"::text FROM \"LiteLLM_Config\" WHERE \"param_name\" = $1";
const RECORD_BASELINE_SQL: &str = "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ($1, to_jsonb($2::text))";
const OPEN_SOURCE_AUTO_ROUTER_LIMIT: Option<usize> = Some(1);

pub struct PostgresTuningBaselineStore {
    pub store: Arc<PostgresStore>,
}

impl PostgresTuningBaselineStore {
    async fn acquire(&self) -> Result<PooledClient, PortError> {
        let session = timeout(DEFAULT_ACQUIRE_TIMEOUT, self.store.session())
            .await
            .map_err(|_elapsed| {
                timeout_failure("tuning baseline acquire", DEFAULT_ACQUIRE_TIMEOUT)
            })?;
        session.map_err(PortError::from_error)
    }
}

fn timeout_failure(operation: &'static str, deadline: Duration) -> PortError {
    PortError::from_error(TableOpsError::<Infallible>::Timeout {
        operation,
        deadline,
    })
}

#[async_trait]
impl TuningBaselineStore for PostgresTuningBaselineStore {
    async fn find_baseline(&self, param_name: &str) -> Result<Option<Json>, PortError> {
        let client = self.acquire().await?;
        let found = match timeout(
            DEFAULT_QUERY_TIMEOUT,
            client.query_opt(FIND_BASELINE_SQL, &[&param_name]),
        )
        .await
        {
            Ok(outcome) => {
                outcome.map_err(|source| PortError::from_error(backend::<Infallible>(source)))?
            }
            Err(_elapsed) => {
                drop(PooledClient::take(client));
                return Err(timeout_failure(
                    "tuning baseline read",
                    DEFAULT_QUERY_TIMEOUT,
                ));
            }
        };
        let Some(row) = found else {
            return Ok(None);
        };
        let stored: Option<String> = row
            .try_get::<_, Option<String>>(0)
            .map_err(|source| PortError::from_error(backend::<Infallible>(source)))?;
        let Some(text) = stored else {
            return Ok(Some(Json::Null));
        };
        let value = serde_json::from_str::<Json>(&text).map_err(PortError::from_error)?;
        Ok(Some(value))
    }

    async fn record_baseline(
        &self,
        param_name: &str,
        param_value: &str,
    ) -> Result<(), BaselineWriteError> {
        let client = self.acquire().await.map_err(BaselineWriteError::Database)?;
        let outcome = timeout(
            DEFAULT_QUERY_TIMEOUT,
            client.execute(RECORD_BASELINE_SQL, &[&param_name, &param_value]),
        )
        .await;
        match outcome {
            Ok(Ok(_rows)) => Ok(()),
            Ok(Err(source)) => {
                let error: DbError<Infallible> = backend(source);
                if is_unique_violation(&error) {
                    Err(BaselineWriteError::UniqueViolation)
                } else {
                    Err(BaselineWriteError::Database(PortError::from_error(error)))
                }
            }
            Err(_elapsed) => {
                drop(PooledClient::take(client));
                Err(BaselineWriteError::Database(timeout_failure(
                    "tuning baseline write",
                    DEFAULT_QUERY_TIMEOUT,
                )))
            }
        }
    }
}

pub struct TuningBaselineParts {
    pub database: DatabaseHandle,
    pub deployment_sync: Arc<DeploymentSync>,
    pub overlay: Arc<AsyncMutex<OverlayState>>,
    pub router: Arc<RouterHandle>,
    pub workers: Arc<Workers>,
    pub cipher: Arc<DbCipher>,
    pub warnings: Arc<Warnings>,
    pub secrets: SecretLookup,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
}

pub struct TuningBaseline {
    parts: TuningBaselineParts,
}

impl TuningBaseline {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(parts: TuningBaselineParts) -> Self {
        Self { parts }
    }

    fn configured_deployments(&self) -> Vec<Deployment> {
        let Some(router) = self.parts.router.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let model_list: Vec<Json> = snapshot
            .models
            .iter()
            .map(|spec| Json::Object(spec.to_json()))
            .collect();
        deployments_from_config(&model_list)
    }
}

fn deployments_from_config(model_list: &[Json]) -> Vec<Deployment> {
    config_deployments(model_list)
        .into_iter()
        .map(|row| Deployment::from_entry(&Json::Object(row.clone())))
        .collect()
}

#[async_trait]
impl TuningGate for TuningBaseline {
    async fn enforce(&self) -> Result<(), StartupCheckError> {
        let configured = self.configured_deployments();
        let stored = decrypt::database_deployments(&self.parts).await?;
        let store = PostgresTuningBaselineStore {
            store: Arc::clone(&self.parts.database.store),
        };
        let _baselines = enforce_tuning_baseline(
            &store,
            &configured,
            stored.as_deref(),
            OPEN_SOURCE_AUTO_ROUTER_LIMIT,
        )
        .await?;
        Ok(())
    }
}
