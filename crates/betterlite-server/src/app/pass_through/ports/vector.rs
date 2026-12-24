use std::fmt::Display;

use async_trait::async_trait;
use axum::extract::Request;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_foundry::vector_stores::environment::{self as azure_search, Params};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_server_ops::milvus_vector_config::{self as milvus_config, MilvusProviderPorts};
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AccessError, ProviderError, VectorAccessPort, VectorProvider, VectorProviderPort,
    VectorRegistryPort, VectorStoreIndex, VectorStoreParams,
};
use betterlite_server_passthrough::passthrough_openai_routes::join_url_paths;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::vertex_passthrough_routes::deps::{StoreAccessError, VertexStoreAccess};

mod tests;

const NO_REGISTRY: &str = "no vector store registry is installed";

// litellm.vector_store_registry and litellm.vector_store_index_registry left None; B9998 swaps in the registries it loads
pub struct VectorRegistryAdapter;

impl VectorRegistryPort for VectorRegistryAdapter {
    fn has_index_registry(&self) -> bool {
        false
    }

    fn has_store_registry(&self) -> bool {
        false
    }

    fn is_index(&self, _name: &str) -> bool {
        false
    }

    fn index_by_name(&self, _name: &str) -> Option<VectorStoreIndex> {
        None
    }

    fn store_by_name(&self, _vector_store_name: &str) -> Option<ManagedVectorStore> {
        None
    }
}

// every check fails closed, as no registry is there to say a caller may reach a store
pub struct VectorAccessAdapter;

#[async_trait]
impl VectorAccessPort for VectorAccessAdapter {
    async fn assert_store_access(
        &self,
        _store: &ManagedVectorStore,
        _key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        Err(no_registry())
    }

    fn check_index_endpoint(
        &self,
        _provider: VectorProvider,
        _index_name: &str,
        _request: &Request,
        _key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError> {
        Err(no_registry())
    }

    fn assert_admin_for_index_create(&self, _key: &UserAPIKeyAuth) -> Result<(), AccessError> {
        Err(no_registry())
    }
}

#[async_trait]
impl VertexStoreAccess for VectorAccessAdapter {
    async fn managed_store(
        &self,
        _vector_store_id: &str,
    ) -> Result<Option<ManagedVectorStore>, StoreAccessError> {
        Ok(None)
    }

    // assert_user_can_access_vector_store, the one check the vector store routes run too
    async fn assert_access(
        &self,
        store: &ManagedVectorStore,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), StoreAccessError> {
        self.assert_store_access(store, auth)
            .await
            .map_err(|error| StoreAccessError {
                status: error.status,
                detail: error.detail,
            })
    }
}

// ProviderConfigManager.get_provider_vector_stores_config: AzureAIVectorStoreConfig and MilvusVectorStoreConfig
pub struct VectorProviderAdapter {
    pub milvus: MilvusProviderPorts,
}

impl VectorProviderAdapter {
    // get_provider_vector_stores_config: the config object each provider answers through
    fn config(&self, provider: VectorProvider) -> &dyn StoreConfig {
        match provider {
            VectorProvider::Milvus => &self.milvus,
            VectorProvider::AzureAi => &AzureSearch,
        }
    }
}

impl VectorProviderPort for VectorProviderAdapter {
    fn has_config(&self, provider: VectorProvider) -> bool {
        match provider {
            VectorProvider::Milvus | VectorProvider::AzureAi => true,
        }
    }

    fn auth_headers(
        &self,
        provider: VectorProvider,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError> {
        self.config(provider).auth_credentials(litellm_params)
    }

    fn complete_url(
        &self,
        provider: VectorProvider,
        litellm_params: &VectorStoreParams,
    ) -> Result<String, ProviderError> {
        self.config(provider).store_url(litellm_params)
    }

    // milvus_proxy_route: httpx.URL(endpoint).path with a leading slash, joined under the base path
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, ProviderError> {
        let path = if endpoint.starts_with('/') {
            endpoint.to_owned()
        } else {
            format!("/{endpoint}")
        };
        answered(join_url_paths(base, &path, ProviderId::Milvus))
    }
}

// BaseVectorStoreConfig's two reads the pass-through routes make
trait StoreConfig {
    fn auth_credentials(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError>;

    fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError>;
}

impl StoreConfig for MilvusProviderPorts {
    fn auth_credentials(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError> {
        answered(milvus_config::auth_headers(litellm_params))
    }

    fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError> {
        answered(self.complete_url(litellm_params))
    }
}

// AzureAIVectorStoreConfig, which reads nothing but litellm_params
struct AzureSearch;

impl StoreConfig for AzureSearch {
    // get_auth_credentials answers secret header values, which the route sends as plain text
    fn auth_credentials(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError> {
        let search = search_params(litellm_params);
        let credentials = answered(azure_search::auth_credentials(&search))?;
        Ok(credentials
            .headers
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect())
    }

    fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError> {
        let api_base = litellm_params.api_base.as_deref();
        answered(azure_search::complete_url(
            api_base,
            &search_params(litellm_params),
        ))
    }
}

// with no registry nothing can prove a caller may reach a store
fn no_registry() -> AccessError {
    AccessError {
        status: 500,
        detail: NO_REGISTRY.to_owned(),
    }
}

// a provider config error reaches the route as its text, the ValueError message LiteLLM answers with
fn answered<T, E: Display>(result: Result<T, E>) -> Result<T, ProviderError> {
    result.map_err(|error| ProviderError {
        message: error.to_string(),
    })
}

// AzureAIVectorStoreConfig reads litellm_params as a dict, so the two keys it reads go back into one
fn search_params(litellm_params: &VectorStoreParams) -> Params {
    let mut params = Params::new();
    if let Some(api_key) = &litellm_params.api_key {
        params.insert(
            "api_key".to_owned(),
            Json::Text(api_key.expose_secret().to_owned()),
        );
    }
    if let Some(service) = &litellm_params.azure_search_service_name {
        params.insert(
            "azure_search_service_name".to_owned(),
            Json::Text(service.clone()),
        );
    }
    params
}
