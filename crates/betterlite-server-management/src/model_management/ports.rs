use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use indexmap::IndexMap;

use super::error::DependencyError;
use crate::model_listing::available::AvailableModelsRequest;

// get_complete_model_list's arguments the admin listing passes: empty key and team grants, the router's names, the global user model and the wildcard flag.
#[derive(Clone, Copy, Debug)]
pub struct CatalogRequest<'request> {
    pub proxy_model_list: &'request [String],
    pub key_models: &'request [String],
    pub team_models: &'request [String],
    pub model_access_groups: &'request IndexMap<String, Vec<String>>,
    pub user_model: Option<&'request str>,
    pub flags: ListingFlags,
}

// The router, listing, visibility and callback facts the group routes read, injected so a test scripts each answer.
#[async_trait]
pub trait GroupInfoPorts: Send + Sync {
    fn public_model_groups(&self) -> Option<Vec<String>>;
    fn internal_to_public(&self) -> BTreeMap<String, String>;
    fn router_model_names(&self) -> Result<Vec<String>, DependencyError>;
    async fn complete_catalog(
        &self,
        request: &CatalogRequest<'_>,
    ) -> Result<Vec<String>, DependencyError>;
    async fn available_models(
        &self,
        auth: &UserAPIKeyAuth,
        request: &AvailableModelsRequest<'_>,
    ) -> Result<Vec<String>, DependencyError>;
    async fn undiscoverable(
        &self,
        names: &[String],
        auth: &UserAPIKeyAuth,
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, DependencyError>;
    async fn model_group_metadata(
        &self,
        model_group: &str,
    ) -> Result<Option<ModelGroupInfo>, DependencyError>;
    async fn hidden_names(
        &self,
        auth: &UserAPIKeyAuth,
        public_names: &[String],
    ) -> Result<BTreeSet<String>, DependencyError>;
}
