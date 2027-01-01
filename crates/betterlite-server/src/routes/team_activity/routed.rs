use std::collections::{BTreeMap, BTreeSet};

use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::{
    DailyActivityProxyReads, KeyMetadataRow, SpendLogsWindow,
};
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::daily_activity_repository::database::recover_token_digests;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::key_attribution::history::window::HistoryWindow;
use betterlite_db::key_attribution::metadata::KeyMetadata;
use betterlite_db::key_attribution::recovery::{
    attach_user_details, recover_cli_session_keys, recover_daily_spend_owners,
};
use betterlite_db::key_attribution::rows::unresolved_digests;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, get_daily_activity,
};
use chrono::{DateTime, Utc};

pub(super) struct Recovery<'db> {
    pub(super) stores: &'db RoutedStores,
    pub(super) history: SpendLogHistory,
}

pub(crate) async fn read_activity(
    stores: &RoutedStores,
    request: &DailyActivityPageRequest<'_>,
) -> Result<DailySpendPage, PagesError> {
    let repository = DailyActivityRepository {
        database: stores.clone(),
        proxy_reads: Recovery {
            stores,
            history: SpendLogHistory::default(),
        },
        clock: Utc::now,
    };
    get_daily_activity(&repository, request).await
}

type Evidence = BTreeMap<String, KeyMetadata>;

impl DailyActivityProxyReads for Recovery<'_> {
    async fn recover_key_metadata(
        &self,
        mut resolved: BTreeMap<String, KeyMetadataRow>,
        api_keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) -> BTreeMap<String, KeyMetadataRow> {
        let mut evidence = Evidence::new();
        for (key, row) in &mut resolved {
            evidence.insert(
                key.clone(),
                KeyMetadata {
                    key_alias: row.key_alias.take(),
                    team_id: row.team_id.take(),
                    user_id: row.user_id.take(),
                    user_email: row.user_email.take(),
                    key_exists: Some(row.key_exists),
                },
            );
        }
        self.recover_missing(&mut evidence, api_keys, window).await;
        match attach_user_details(self.stores.read_target(), evidence.clone()).await {
            Ok(attached) => evidence = attached,
            Err(error) => tracing::warn!(%error, "could not attach daily key user details"),
        }
        evidence
            .into_iter()
            .map(|(key, metadata)| {
                let (api_key, tags) = resolved
                    .remove(&key)
                    .map_or_else(|| (key.clone(), Vec::new()), |row| (row.api_key, row.tags));
                let row = KeyMetadataRow {
                    api_key,
                    key_alias: metadata.key_alias,
                    team_id: metadata.team_id,
                    user_id: metadata.user_id,
                    user_email: metadata.user_email,
                    key_exists: metadata.key_exists.unwrap_or_default(),
                    tags,
                };
                (key, row)
            })
            .collect()
    }
}

impl Recovery<'_> {
    async fn recover_missing(
        &self,
        evidence: &mut Evidence,
        keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) {
        let candidates = unresolved_digests(evidence, keys);
        match recover_cli_session_keys(self.stores.read_target(), &candidates).await {
            Ok(found) => evidence.extend(found),
            Err(error) => tracing::warn!(%error, "could not recover daily session keys"),
        }
        recover_token_digests(self.stores, &candidates, evidence).await;
        // The two history queries set transaction-local timeouts, so both need the writer.
        let writer = self.stores.writer.as_ref();
        if let Some((start, end)) = window {
            let span = HistoryWindow {
                start: DateTime::<Utc>::from(start).naive_utc(),
                end: DateTime::<Utc>::from(end).naive_utc(),
            };
            let missing = unresolved_digests(evidence, keys);
            let logs = self.history.recover_key_metadata(writer, &missing, &span);
            match logs.await {
                Ok(found) => evidence.extend(found),
                Err(error) => tracing::warn!(%error, "spend log recovery failed"),
            }
        }
        let ownerless = keys_needing_owners(keys, evidence);
        let owners = recover_daily_spend_owners(writer, &ownerless)
            .await
            .inspect_err(|error| tracing::warn!(%error, "could not recover daily key owners"))
            .unwrap_or_default();
        for (key, user) in owners {
            evidence.entry(key).or_default().user_id = Some(user);
        }
    }
}

fn keys_needing_owners(keys: &BTreeSet<String>, evidence: &Evidence) -> BTreeSet<String> {
    keys.iter()
        .filter(|key| {
            evidence.get(*key).is_none_or(|row| {
                !row.key_exists.unwrap_or(false) && row.user_id.as_deref().is_none_or(str::is_empty)
            })
        })
        .cloned()
        .collect()
}
