use std::collections::{BTreeMap, BTreeSet};

use betterlite_analytics::daily_metrics::KeyMetadata;
use betterlite_db::daily_activity_contracts::{KeyMetadataRow, KeySpendRow};
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;

use crate::daily_activity::recovery::window::spend_logs_window;
use crate::daily_activity_routes::repository::KeyActivityRepository;
use crate::daily_activity_routes::response::{KeySpendActivityRow, KeySpendMetrics};
use crate::daily_activity_scopes::build::ResolvedScope;

pub(crate) fn key_metadata(
    api_key: &str,
    metadata: &BTreeMap<String, KeyMetadataRow>,
) -> KeyMetadata {
    metadata
        .get(api_key)
        .map_or_else(KeyMetadata::default, |row| KeyMetadata {
            key_alias: row.key_alias.clone(),
            team_id: row.team_id.clone(),
            user_id: row.user_id.clone(),
            user_email: row.user_email.clone(),
            key_exists: Some(row.key_exists),
        })
}

pub(crate) fn key_activity_row(
    row: KeySpendRow,
    metadata: &BTreeMap<String, KeyMetadataRow>,
) -> KeySpendActivityRow {
    let resolved_metadata = key_metadata(&row.api_key, metadata);
    KeySpendActivityRow {
        api_key: row.api_key,
        metrics: KeySpendMetrics {
            spend: row.spend,
            prompt_tokens: row.prompt_tokens,
            completion_tokens: row.completion_tokens,
            total_tokens: row.total_tokens,
            api_requests: row.api_requests,
            successful_requests: row.successful_requests,
            failed_requests: row.failed_requests,
            cache_read_input_tokens: row.cache_read_input_tokens,
            cache_creation_input_tokens: row.cache_creation_input_tokens,
        },
        metadata: resolved_metadata,
    }
}

pub(crate) async fn key_activity_rows(
    repository: &dyn KeyActivityRepository,
    rows: Vec<KeySpendRow>,
    resolved: &ResolvedScope,
) -> Result<Vec<KeySpendActivityRow>, DailyActivityRepositoryError> {
    let scope = resolved.scope.as_ref();
    let dates = BTreeSet::from([scope.start_date.clone(), scope.end_date.clone()]);
    let window = spend_logs_window(&dates);
    let api_keys: BTreeSet<String> = rows.iter().map(|row| row.api_key.clone()).collect();
    let metadata = repository.key_metadata(&api_keys, window).await?;
    Ok(rows
        .into_iter()
        .map(|row| key_activity_row(row, &metadata))
        .collect())
}
