use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::api::vector_store_search::{Settings, SettingsError};
use betterlite_core::api::vector_store_http_write::{error::ClientError, service::ClientSource};
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::api::vector_store_search::{
    defaults::{Configs, Executors, Filters, Inline},
    error::VectorStoreSearchError,
    service::{SdkDeps, SearchCall, search_call::search},
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_server_ops::server_registries::vectors::VectorStores;

use crate::state::ServerState;

mod tests;

pub struct ServerVectorSearch<'state> {
    configs: Configs,
    client: ProxiedClient,
    stores: Arc<VectorStores>,
    environment: &'state BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("invalid vector store search settings")]
    Settings(#[source] Box<SettingsError>),
    #[error("vector store search failed")]
    Search(#[source] Box<VectorStoreSearchError>),
}

impl ClientSource for ServerVectorSearch<'_> {
    type Client = ProxiedClient;

    fn client(&self, _ssl_verify: Option<bool>) -> Result<Self::Client, ClientError> {
        Ok(self.client.clone())
    }
}

impl<'state> ServerVectorSearch<'state> {
    #[must_use]
    pub fn from_state(state: &'state ServerState) -> Self {
        let sections = &state.config.sections;
        let settings = &sections.resource_sdk_settings;
        let globals = LiteLlmGlobals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            organization: settings.organization.clone(),
        };
        Self {
            configs: Configs {
                credentials: sections.openai_credentials.clone(),
                globals,
                env_api_key: settings.openai_api_key.clone(),
            },
            client: state.shared.client.clone(),
            stores: Arc::clone(&state.shared.vector_stores),
            environment: &state.shared.environment,
        }
    }

    pub async fn search(
        &self,
        call: &SearchCall<'_>,
        log: &mut LogContext<'_, '_>,
    ) -> Result<Json, SearchError> {
        let registry = self.registry(call.vector_store_id);
        let deps = SdkDeps {
            configs: &self.configs,
            filters: &Filters,
            executors: &Executors,
            signing: &Inline,
            registry: registry.as_ref(),
            source: self,
            supplied: None,
            settings: Settings::load(self.environment)
                .map_err(|source| SearchError::Settings(Box::new(source)))?,
        };
        search(&deps, call, log)
            .await
            .map_err(|source| SearchError::Search(Box::new(source)))
    }

    // A later matching record may hold the credential name. Release the read lock before I/O.
    fn registry(&self, id: &str) -> Option<VectorStoreRegistry> {
        let held = self
            .stores
            .stores
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let live = held.as_ref()?;
        let stores = live
            .stores
            .iter()
            .filter(|record| record.vector_store_id.as_deref() == Some(id))
            .cloned()
            .collect();
        Some(VectorStoreRegistry {
            stores,
            clock: Arc::clone(&live.clock),
            credentials: Arc::clone(&live.credentials),
        })
    }
}
