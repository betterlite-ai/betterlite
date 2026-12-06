use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::combined_key_read::sql::COMBINED_KEY_SQL;
use betterlite_db::combined_key_read::view::{CombinedKeyView, epoch_decimal};
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::key_hash::KeyHash;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::Utc;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

#[cfg(test)]
mod tests;

// Virtual keys read straight from the configured database until B870's identity store is installed.
pub(super) struct DatabaseResolver {
    store: Arc<PostgresStore>,
}

impl DatabaseResolver {
    pub(super) fn for_state(state: &Arc<ServerState>) -> Option<Arc<dyn MasterKeyResolver>> {
        let store = cli_writer_store(state)?;
        let resolver: Arc<dyn MasterKeyResolver> = Arc::new(Self { store });
        Some(resolver)
    }
}

#[async_trait]
impl MasterKeyResolver for DatabaseResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        read_key(&self.store, hashed_token)
            .await
            .map_err(|error| error.failure())
    }
}

// get_key_object's combined view joins the key with its team, budget, project and organization first.
async fn read_key(
    store: &PostgresStore,
    hashed_token: &str,
) -> Result<UserAPIKeyAuth, KeyLookupError> {
    let session = store.session().await.map_err(|error| {
        KeyLookupError::Read(KeyReadError::Database(DatabaseFailure::Reported(DbError {
            error_type: ErrorType::Connect,
            message: error.to_string(),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })))
    })?;
    let hash = KeyHash::from(hashed_token);
    let row = session
        .query_opt(COMBINED_KEY_SQL, &[&hash])
        .await
        .map_err(driver_failure)?;
    let Some(found) = row else {
        return Err(KeyLookupError::MissingKey {
            key: hashed_token.to_owned(),
        });
    };
    let row_text: String = found.try_get(0).map_err(driver_failure)?;
    key_from_row(&row_text)
}

// UserAPIKeyAuth.model_validate(row.model_dump(exclude_none=True)): a null row field reads as its default.
fn key_from_row(row_text: &str) -> Result<UserAPIKeyAuth, KeyLookupError> {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(row_text).map_err(KeyLookupError::Json)?;
    let view = CombinedKeyView::construct(fields, epoch_decimal(Utc::now()))
        .map_err(|error| KeyLookupError::Read(KeyReadError::View(error)))?;
    let view_text = serde_json::to_string(&view).map_err(KeyLookupError::Json)?;
    let mut view_fields: BTreeMap<String, JsonData> =
        serde_json::from_str(&view_text).map_err(KeyLookupError::Json)?;
    view_fields.retain(|_, value| !matches!(value, JsonData::Null));
    UserAPIKeyAuth::construct(AuthInput::Dict(view_fields))
        .map_err(|error| KeyLookupError::Row(Box::new(error)))
}

fn driver_failure(driver: tokio_postgres::Error) -> KeyLookupError {
    KeyLookupError::Read(KeyReadError::Database(DatabaseFailure::Driver(Arc::new(
        DriverError { driver },
    ))))
}
