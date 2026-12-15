use std::sync::Arc;

use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::db_row_decrypt::deployments::decrypt_model_rows;
use betterlite_server_management::db_row_decrypt::rows::read_model_rows;

use super::TuningBaselineParts;
use crate::background_jobs::adapters::worker::{merge_oidc_cache, run_off_runtime};
use crate::startup_checks::tuning::Deployment;

pub(super) async fn database_deployments(parts: &TuningBaselineParts) -> Option<Vec<Deployment>> {
    let rows = read_rows(parts).await?;
    let entries = decrypt_rows(parts, rows).await?;
    Some(
        entries
            .into_iter()
            .map(|entry| Deployment::from_entry(&Json::Object(entry)))
            .collect(),
    )
}

async fn read_rows(parts: &TuningBaselineParts) -> Option<Vec<ProxyModelTable>> {
    if parts.database.store.pool.is_some() {
        let client = parts.database.client();
        read_model_rows(Some(client)).await
    } else {
        read_model_rows(None).await
    }
}

async fn decrypt_rows(
    parts: &TuningBaselineParts,
    rows: Vec<ProxyModelTable>,
) -> Option<Vec<JsonObject>> {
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
    .await;
    let (decoded, fetched) = match outcome {
        Ok(pair) => pair,
        Err(error) => {
            tracing::warn!(
                "Heuristic-v1 tuning baseline unavailable, gate not enforced this boot: {error}"
            );
            return None;
        }
    };
    merge_oidc_cache(&parts.secrets, fetched);
    match decoded {
        Ok(entries) => Some(entries),
        Err(error) => {
            tracing::warn!(
                "Heuristic-v1 tuning baseline unavailable, gate not enforced this boot: {error}"
            );
            None
        }
    }
}
