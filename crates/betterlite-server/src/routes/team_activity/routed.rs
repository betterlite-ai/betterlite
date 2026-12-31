use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::daily_activity_contracts::{
    DailyActivityProxyReads, KeyMetadataRow, SpendLogsWindow,
};
use betterlite_db::daily_activity_repository::DailyActivityRepository;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::key_attribution::history::window::HistoryWindow;
use betterlite_db::key_attribution::metadata::KeyMetadata;
use betterlite_db::key_attribution::recovery::{
    attach_user_details, recover_cli_session_keys, recover_daily_spend_owners,
    recover_double_hashed_keys,
};
use betterlite_db::key_attribution::rows::unresolved_digests;
use chrono::{DateTime, Utc};

pub(crate) type SpendRepository =
    DailyActivityRepository<RoutedStores, Recovery, fn() -> DateTime<Utc>>;

pub(crate) struct Recovery {
    stores: RoutedStores,
    history: SpendLogHistory,
}

pub(crate) fn activity_repository(stores: &RoutedStores) -> SpendRepository {
    SpendRepository {
        database: stores.clone(),
        proxy_reads: Recovery {
            stores: stores.clone(),
            history: SpendLogHistory::default(),
        },
        clock: Utc::now,
    }
}

type Evidence = BTreeMap<String, KeyMetadata>;

impl DailyActivityProxyReads for Recovery {
    async fn recover_key_metadata(
        &self,
        mut resolved: BTreeMap<String, KeyMetadataRow>,
        api_keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) -> BTreeMap<String, KeyMetadataRow> {
        let mut evidence = Evidence::new();
        for (key, row) in &resolved {
            evidence.insert(
                key.clone(),
                KeyMetadata {
                    key_alias: row.key_alias.clone(),
                    team_id: row.team_id.clone(),
                    user_id: row.user_id.clone(),
                    user_email: row.user_email.clone(),
                    key_exists: Some(row.key_exists),
                },
            );
        }
        self.identities(&mut evidence, api_keys, window).await;
        self.owners(&mut evidence, api_keys).await;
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

impl Recovery {
    async fn identities(
        &self,
        evidence: &mut Evidence,
        keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) {
        let sessions = unresolved_digests(evidence, keys);
        match recover_cli_session_keys(self.stores.read_target(), &sessions).await {
            Ok(found) => evidence.extend(found),
            Err(error) => tracing::warn!(%error, "could not recover daily session keys"),
        }
        let hashes = unresolved_digests(evidence, keys);
        match recover_double_hashed_keys(self.stores.read_target(), &hashes).await {
            Ok(found) => evidence.extend(found),
            Err(error) => tracing::warn!(%error, "could not recover daily key digests"),
        }
        // The page builds this window from UTC dates. Both timeout-bounded probes run in writer transactions.
        if let Some((start, end)) = window {
            let span = HistoryWindow {
                start: DateTime::<Utc>::from(start).naive_utc(),
                end: DateTime::<Utc>::from(end).naive_utc(),
            };
            let missing = unresolved_digests(evidence, keys);
            match self
                .history
                .recover_key_metadata(&self.stores.writer, &missing, &span)
                .await
            {
                Ok(found) => evidence.extend(found),
                Err(error) => tracing::warn!(%error, "spend log recovery failed"),
            }
        }
    }

    async fn owners(&self, evidence: &mut Evidence, keys: &BTreeSet<String>) {
        let missing = keys
            .iter()
            .filter(|key| {
                evidence.get(*key).is_none_or(|row| {
                    !row.key_exists.unwrap_or(false)
                        && row.user_id.as_deref().is_none_or(str::is_empty)
                })
            })
            .cloned()
            .collect();
        match recover_daily_spend_owners(&self.stores.writer, &missing).await {
            Ok(owners) => {
                for (key, user) in owners {
                    evidence.entry(key).or_default().user_id = Some(user);
                }
            }
            Err(error) => tracing::warn!(%error, "could not recover daily key owners"),
        }
    }
}
