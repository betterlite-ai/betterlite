use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::db_row_decrypt::deployments::decrypt_model_rows;

use super::TuningBaselineParts;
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
    decrypt_model_rows(
        &rows,
        parts.cipher.as_ref(),
        &parts.secrets,
        &environment,
        parts.warnings.as_ref(),
    )
    .await
    .map_err(StartupCheckError::from)
}
