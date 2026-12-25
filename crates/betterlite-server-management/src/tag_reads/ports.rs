use async_trait::async_trait;
use betterlite_analytics::daily_metrics::DailySpendPage;

use crate::organization_activity::DailyActivityFailure;
use crate::tag_reads::error::TagReadError;
use crate::tag_reads::records::{DynamicTagGroup, StoredTagRow};
use crate::tag_reads::scope::TagApiKeyFilter;

// The three reads /tag/info and /tag/list issue against the tag and daily spend tables.
#[async_trait]
pub trait TagReadStore: Send + Sync {
    async fn user_tokens(&self, user_id: &str) -> Result<Vec<String>, TagReadError>;
    async fn stored_tags(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<StoredTagRow>, TagReadError>;
    async fn dynamic_tag_groups(
        &self,
        api_keys: Option<&[String]>,
        start_date: Option<&str>,
        end_date: Option<&str>,
    ) -> Result<Vec<DynamicTagGroup>, TagReadError>;
}

// Everything B3091's get_daily_activity receives for litellm_dailytagspend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDailyActivityRequest {
    pub tags: Option<Vec<String>>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: TagApiKeyFilter,
    pub page: i64,
    pub page_size: i64,
}

// get_daily_activity behind a port, so this crate never depends on the spend crate that owns it.
#[async_trait]
pub trait TagDailyActivity: Send + Sync {
    async fn daily_activity(
        &self,
        request: TagDailyActivityRequest,
    ) -> Result<DailySpendPage, DailyActivityFailure>;
}
