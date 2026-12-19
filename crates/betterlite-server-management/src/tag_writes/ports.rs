use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;

use crate::tag_writes::error::TagWriteError;
use crate::tag_writes::records::{TagRecord, TagRequest};

// _PrismaTagTable and _PrismaModelTable: the tag and model table actions the three routes issue.
#[async_trait]
pub trait TagStore: Send + Sync {
    async fn find_tag(&self, name: &str) -> Result<Option<TagRecord>, TagWriteError>;
    async fn create_tag(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<TagRecord, TagWriteError>;
    async fn update_tag(
        &self,
        name: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<Option<TagRecord>, TagWriteError>;
    async fn delete_tag(&self, name: &str) -> Result<bool, TagWriteError>;
    async fn model_names(
        &self,
        model_ids: &[String],
    ) -> Result<BTreeMap<String, String>, TagWriteError>;
    async fn model_params(&self, model_id: &str) -> Result<Option<JsonData>, TagWriteError>;
    async fn store_model_params(
        &self,
        model_id: &str,
        params: JsonData,
    ) -> Result<(), TagWriteError>;
}

// B734's evict_and_broadcast, injected because a task checkout has no live user_api_key_cache to reach.
#[async_trait]
pub trait TagCacheEviction: Send + Sync {
    async fn evict(&self, cache_keys: &[String]);
}

// The fields get_deployments_by_model returns; _add_tag_to_deployment reads only model_info.id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDeployment {
    pub model_id: String,
}

// get_deployments_by_model: the id match first, then every deployment the name lists.
pub trait DeploymentLookup: Send + Sync {
    fn deployments_by_model(&self, model: &str) -> Vec<TagDeployment>;
}

// handle_budget_for_entity over the caller's identity and the configured reset settings.
#[async_trait]
pub trait BudgetHandoff: Send + Sync {
    async fn budget_for_tag(
        &self,
        request: &TagRequest,
        existing_budget_id: Option<&str>,
        budget_duration_cleared: bool,
    ) -> Result<Option<String>, TagWriteError>;
}
