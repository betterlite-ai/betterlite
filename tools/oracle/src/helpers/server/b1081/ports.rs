use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedRowsQuery, ManagedVectorStoreCache, ManagedVectorStoreRows, VectorStoreRow,
    VectorStoreRowsFailure,
};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamRequest;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_context::resource_config_selection::vector_stores::{
    VectorStoreFilesConfigTag, VectorStoresConfigTag,
};
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::managed_resource_rows::files::ManagedVectorStoresTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreIndexEndpoints;
use betterlite_openai::vector_stores::{file_endpoints, store_endpoints};
use indexmap::IndexMap;

// the router is absent in LiteLLM too (llm_router=None), so no deployment ever answers
pub(super) struct Catalog;

impl CredentialSource for Catalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        _model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

impl CredentialCatalog for Catalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(Vec::new())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(Vec::new())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

pub(super) struct Grants;

#[async_trait]
impl ModelGrant<Catalog> for Grants {
    type Error = ProxyException;

    async fn authorize(&self, _request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        Ok(())
    }
}

// every lookup port answers as an empty database would: no cached store, no row, no permission, no team
pub(super) struct Ports;

#[async_trait]
impl ManagedVectorStoreCache for Ports {
    async fn read(&self, _key: &str) -> Result<Option<ManagedVectorStoresTable>, PayloadError> {
        Ok(None)
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn write(
        &self,
        _key: &str,
        _row: &ManagedVectorStoresTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

#[async_trait]
impl ManagedVectorStoreRows for Ports {
    async fn by_uuids(
        &self,
        _query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl ObjectPermissionLookup for Ports {
    fn has_database(&self) -> bool {
        false
    }

    async fn load_permission(
        &self,
        _object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        Ok(None)
    }
}

#[async_trait]
impl TeamLoader for Ports {
    async fn load_team(
        &self,
        request: TeamRequest<'_>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        Err(TeamLookupError::TeamNotFound {
            team_id: request.team_id.to_owned(),
        })
    }
}

#[async_trait]
impl UiSessionTeams for Ports {
    fn has_database(&self) -> bool {
        false
    }

    async fn user_teams(
        &self,
        _user_id: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        Ok(Some(Vec::new()))
    }
}

pub(super) struct Tables;

impl VectorEndpointTables for Tables {
    fn store_endpoints(&self, _config: VectorStoresConfigTag) -> VectorStoreIndexEndpoints {
        store_endpoints()
    }

    fn file_endpoints(&self, _config: VectorStoreFilesConfigTag) -> VectorStoreIndexEndpoints {
        file_endpoints()
    }
}
