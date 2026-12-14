use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::errors::{DbError, backend, is_unique_violation};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_predicates::lists::config_deployments;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::db_row_decrypt::deployments::decrypt_model_rows;
use betterlite_server_management::db_row_decrypt::rows::read_model_rows;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use tokio::sync::Mutex as AsyncMutex;

use super::super::ports::TuningGate;
use crate::db_config_overlay::state::OverlayState;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::error::StartupCheckError;
use crate::startup_checks::tuning::Deployment;
use crate::startup_checks::tuning_baseline::{
    BaselineWriteError, TUNING_BASELINE_PARAM_NAME, TuningBaselineStore, enforce_tuning_baseline,
};

const FIND_BASELINE_SQL: &str =
    "SELECT \"param_value\"::text FROM \"LiteLLM_Config\" WHERE \"param_name\" = $1";
const RECORD_BASELINE_SQL: &str = "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ($1, to_jsonb($2::text))";
const OPEN_SOURCE_AUTO_ROUTER_LIMIT: Option<usize> = Some(1);

pub struct PostgresTuningBaselineStore {
    store: Arc<PostgresStore>,
}

impl PostgresTuningBaselineStore {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 and the tuning gate build this store over the shared PostgresStore
    pub const fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TuningBaselineStore for PostgresTuningBaselineStore {
    async fn find_baseline(&self, param_name: &str) -> Result<Option<Json>, PortError> {
        let client = self.store.session().await.map_err(PortError::from_error)?;
        let found = client
            .query_opt(FIND_BASELINE_SQL, &[&param_name])
            .await
            .map_err(|source| PortError::from_error(backend::<Infallible>(source)))?;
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
        let client = self
            .store
            .session()
            .await
            .map_err(|source| BaselineWriteError::Database(PortError::from_error(source)))?;
        let outcome = client
            .execute(RECORD_BASELINE_SQL, &[&param_name, &param_value])
            .await;
        match outcome {
            Ok(_rows) => Ok(()),
            Err(source) => {
                let error: DbError<Infallible> = backend(source);
                if is_unique_violation(&error) {
                    Err(BaselineWriteError::UniqueViolation)
                } else {
                    Err(BaselineWriteError::Database(PortError::from_error(error)))
                }
            }
        }
    }
}

pub struct TuningBaselineParts {
    pub database: DatabaseHandle,
    pub overlay: Arc<AsyncMutex<OverlayState>>,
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

    async fn configured_deployments(&self) -> Vec<Deployment> {
        let snapshot = self.parts.overlay.lock().await.config.snapshot();
        deployments_from_config(&snapshot)
    }

    async fn database_deployments(&self) -> Option<Vec<Deployment>> {
        let found = if self.parts.database.store.pool.is_some() {
            let client = self.parts.database.client();
            read_model_rows(Some(client)).await
        } else {
            read_model_rows(None).await
        };
        let rows = found?;
        let environment = self.parts.environment.lock().await.clone();
        let entries = match decrypt_model_rows(
            &rows,
            self.parts.cipher.as_ref(),
            &self.parts.secrets,
            &environment,
            self.parts.warnings.as_ref(),
        ) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    "Heuristic-v1 tuning baseline unavailable, gate not enforced this boot: {error}"
                );
                return None;
            }
        };
        Some(entries.into_iter().map(deployment_from_entry).collect())
    }
}

fn deployments_from_config(snapshot: &BTreeMap<String, JsonValue>) -> Vec<Deployment> {
    let Some(JsonValue::Array(entries)) = snapshot.get("model_list") else {
        return Vec::new();
    };
    let model_list: Vec<Json> = entries.iter().map(config_json).collect();
    config_deployments(&model_list)
        .into_iter()
        .map(|row| deployment_from_entry(row.clone()))
        .collect()
}

fn deployment_from_entry(entry: JsonObject) -> Deployment {
    Deployment::from_entry(&Json::Object(entry))
}

#[async_trait]
impl TuningGate for TuningBaseline {
    async fn enforce(&self) -> Result<(), StartupCheckError> {
        let configured = self.configured_deployments().await;
        let stored = self.database_deployments().await;
        let store = PostgresTuningBaselineStore::new(Arc::clone(&self.parts.database.store));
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

fn config_json(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(config_json).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), config_json(item)))
                .collect(),
        ),
    }
}
