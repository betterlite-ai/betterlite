use std::sync::Arc;

use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::db_row_decrypt::deployments::decrypt_model_rows;

use super::TuningBaselineParts;
use crate::background_jobs::adapters::worker::{merge_oidc_cache, run_off_runtime};
use crate::startup_checks::error::StartupCheckError;
use crate::startup_checks::tuning::Deployment;

pub(super) async fn database_deployments(
    parts: &TuningBaselineParts,
) -> Result<Option<Vec<Deployment>>, StartupCheckError> {
    let Some(rows) = read_rows(parts).await else {
        return Ok(None);
    };
    let entries = decrypt_rows(parts, rows).await?;
    Ok(Some(
        entries
            .into_iter()
            .map(|entry| Deployment::from_entry(&Json::Object(entry)))
            .collect(),
    ))
}

async fn read_rows(parts: &TuningBaselineParts) -> Option<Vec<ProxyModelTable>> {
    if parts.database.store.pool.is_some() {
        let client = parts.database.client();
        parts
            .deployment_sync
            .read_model_rows_and_rebuild_catalog(Some(client))
            .await
    } else {
        parts
            .deployment_sync
            .read_model_rows_and_rebuild_catalog(None)
            .await
    }
}

async fn decrypt_rows(
    parts: &TuningBaselineParts,
    rows: Vec<ProxyModelTable>,
) -> Result<Vec<JsonObject>, StartupCheckError> {
    let environment = parts.environment.lock().await.clone();
    let cipher = Arc::clone(&parts.cipher);
    let warnings = Arc::clone(&parts.warnings);
    let lookup = parts.secrets.clone();
    let outcome = run_off_runtime(&parts.workers, move || {
        let decoded = decrypt_model_rows(
            &rows,
            cipher.as_ref(),
            &lookup,
            &environment,
            warnings.as_ref(),
        );
        (decoded, lookup)
    })
    .await
    .map_err(|error| StartupCheckError::TuningBaselineWorker(Box::new(error)))?;
    let (decoded, fetched) = outcome;
    merge_oidc_cache(&parts.secrets, fetched);
    decoded.map_err(StartupCheckError::from)
}
