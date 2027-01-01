use std::fmt::Display;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_core::api::vector_tool_selection::selection::get_vector_store_by_name;
use betterlite_foundry::vector_stores::environment::{self as azure_search, Params};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_server_ops::milvus_vector_config::{self as milvus_config, MilvusProviderPorts};
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_passthrough::passthrough_azure_milvus::{
    ProviderError, VectorProvider, VectorProviderPort, VectorRegistryPort, VectorStoreIndex,
    VectorStoreParams,
};
use betterlite_server_passthrough::passthrough_openai_routes::join_url_paths;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

pub mod access;

mod tests;

// litellm.vector_store_registry and litellm.vector_store_index_registry as B9998 loads them; an empty registry still exists
pub struct VectorRegistryAdapter {
    pub vector_stores: Arc<VectorStores>,
}

impl VectorRegistryPort for VectorRegistryAdapter {
    fn has_index_registry(&self) -> bool {
        self.vector_stores
            .indexes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn has_store_registry(&self) -> bool {
        self.vector_stores
            .stores
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    // is_vector_store_index: B1062's index registry matches the name exactly, as the by-name read does
    fn is_index(&self, name: &str) -> bool {
        self.index_by_name(name).is_some()
    }

    // get_vector_store_index_by_name: the two litellm_params fields the routes read
    fn index_by_name(&self, name: &str) -> Option<VectorStoreIndex> {
        registry_read(&self.vector_stores.indexes, |registry| {
            let index = registry.find_by_name(name)?;
            Some(VectorStoreIndex {
                vector_store_name: index.litellm_params.vector_store_name.clone(),
                vector_store_index: index.litellm_params.vector_store_index.clone(),
            })
        })
    }

    // B1063's get_litellm_managed_vector_store_from_registry_by_name, with no database fallback
    fn store_by_name(&self, vector_store_name: &str) -> Option<ManagedVectorStore> {
        registry_read(&self.vector_stores.stores, |registry| {
            get_vector_store_by_name(registry, vector_store_name).map(ManagedVectorStore)
        })
    }
}

// one read of a registry that stays None until a loader creates it
fn registry_read<R, T, F>(registry: &RwLock<Option<R>>, read: F) -> Option<T>
where
    F: FnOnce(&R) -> Option<T>,
{
    registry
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(read)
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

#[async_trait]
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

    async fn complete_url(
        &self,
        provider: VectorProvider,
        litellm_params: &VectorStoreParams,
    ) -> Result<String, ProviderError> {
        self.config(provider).store_url(litellm_params).await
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
#[async_trait]
trait StoreConfig: Sync {
    fn auth_credentials(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError>;

    async fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError>;
}

#[async_trait]
impl StoreConfig for MilvusProviderPorts {
    fn auth_credentials(
        &self,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError> {
        answered(milvus_config::auth_headers(litellm_params))
    }

    async fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError> {
        answered(self.complete_url(litellm_params).await)
    }
}

// AzureAIVectorStoreConfig, which reads nothing but litellm_params
struct AzureSearch;

#[async_trait]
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

    async fn store_url(&self, litellm_params: &VectorStoreParams) -> Result<String, ProviderError> {
        let api_base = litellm_params.api_base.as_deref();
        answered(azure_search::complete_url(
            api_base,
            &search_params(litellm_params),
        ))
    }
}

// a provider config error reaches the route as its text, the ValueError message LiteLLM answers with
fn answered<T, E>(result: Result<T, E>) -> Result<T, ProviderError>
where
    E: Display,
{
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
