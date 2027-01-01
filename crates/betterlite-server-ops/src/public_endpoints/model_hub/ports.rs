use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::group::ModelGroupInfo;

use super::health::HealthCheck;

// llm_router.get_model_group_info: the router's metadata for one model group, None when it holds none.
pub trait ModelGroupCatalog: Send + Sync {
    fn model_group_info(&self, name: &str) -> Result<Option<ModelGroupInfo>, CatalogError>;
}

// llm_router as each request finds it: None until a router is installed, so nothing freezes its absence at mount.
pub trait RouterSource: Send + Sync {
    fn current(&self) -> Option<Arc<dyn ModelGroupCatalog>>;
}

// litellm.public_model_groups: None until an operator publishes groups, which publishes no rows.
pub trait PublicModelGroups: Send + Sync {
    fn groups(&self) -> Option<Vec<String>>;
}

// get_all_latest_health_checks and get_latest_health_checks_for_models: B7640's fetches log a store read failure and answer no rows.
#[async_trait]
pub trait HealthSnapshots: Send + Sync {
    async fn latest(&self) -> Vec<HealthCheck>;
    async fn latest_for_models(&self, model_names: &[String]) -> Vec<HealthCheck>;
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("the model group metadata lookup failed: {0}")]
    Lookup(#[source] GroupInfoError<ResolutionError>),
}
