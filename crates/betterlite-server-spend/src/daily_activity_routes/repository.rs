use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::daily_activity_contracts::{
    DailyActivityScope, KeyMetadataRow, KeyPage, KeySpendRow, SpendLogsWindow,
};
use betterlite_db::daily_activity_repository::{
    DailyActivityRepository, DailyActivityRepositoryError,
};
use chrono::{DateTime, Utc};

use crate::daily_activity::recovery::reads::ProxyDailyActivityReads;
use crate::daily_activity_common::{DailyActivityDependencies, StoreActivityDatabase};

pub(crate) type SpendActivityRepository =
    DailyActivityRepository<StoreActivityDatabase, ProxyDailyActivityReads, fn() -> DateTime<Utc>>;

#[async_trait]
pub(crate) trait KeyActivityRepository: Send + Sync {
    async fn key_page(
        &self,
        scope: &DailyActivityScope,
        offset: i64,
        limit: i64,
    ) -> Result<KeyPage, DailyActivityRepositoryError>;

    async fn model_top_keys(
        &self,
        scope: &DailyActivityScope,
        model_group: &str,
        by_model_group: bool,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError>;

    async fn cache_leakage_keys(
        &self,
        scope: &DailyActivityScope,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError>;

    async fn key_metadata(
        &self,
        api_keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) -> Result<BTreeMap<String, KeyMetadataRow>, DailyActivityRepositoryError>;
}

#[async_trait]
impl KeyActivityRepository for SpendActivityRepository {
    async fn key_page(
        &self,
        scope: &DailyActivityScope,
        offset: i64,
        limit: i64,
    ) -> Result<KeyPage, DailyActivityRepositoryError> {
        DailyActivityRepository::key_page(self, scope, offset, limit).await
    }

    async fn model_top_keys(
        &self,
        scope: &DailyActivityScope,
        model_group: &str,
        by_model_group: bool,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError> {
        DailyActivityRepository::model_top_keys(self, scope, model_group, by_model_group, limit)
            .await
    }

    async fn cache_leakage_keys(
        &self,
        scope: &DailyActivityScope,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError> {
        DailyActivityRepository::cache_leakage_keys(self, scope, limit).await
    }

    async fn key_metadata(
        &self,
        api_keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) -> Result<BTreeMap<String, KeyMetadataRow>, DailyActivityRepositoryError> {
        DailyActivityRepository::key_metadata(self, api_keys, window).await
    }
}

pub(crate) enum RepositorySource {
    Built(DailyActivityDependencies),
    Test(Arc<dyn KeyActivityRepository>),
}

impl RepositorySource {
    pub(crate) fn repository(&self) -> &dyn KeyActivityRepository {
        match self {
            Self::Built(dependencies) => &dependencies.repository,
            Self::Test(repository) => repository.as_ref(),
        }
    }
}
