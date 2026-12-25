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
    found: Option<Vec<ProxyModelTable>>,
) -> Result<Option<Vec<Deployment>>, StartupCheckError> {
    let Some(rows) = found else {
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
    .await?;
    let (decoded, fetched) = outcome;
    merge_oidc_cache(&parts.secrets, fetched);
    decoded.map_err(StartupCheckError::from)
}
