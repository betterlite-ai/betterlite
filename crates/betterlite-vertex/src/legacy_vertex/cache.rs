use std::marker::PhantomData;
use std::sync::Arc;

use betterlite_cache::evicted_client_closer::EvictableClient;
use betterlite_cache::llm_client_cache::{LlmClientCache, LlmClientCacheError};

// the source's f-string renders a missing project or location as Python's None
const NONE: &str = "None";

// LiteLLM's _get_client_cache_key: one unescaped hyphen concatenation over the three values
#[must_use]
pub fn cache_key(model: &str, project: Option<&str>, location: Option<&str>) -> String {
    let project_part = project.unwrap_or(NONE);
    let location_part = location.unwrap_or(NONE);
    format!("{model}-{project_part}-{location_part}")
}

// The cache read is all the source's completion does; _set_client_in_cache has no caller at the pin
pub trait ClientCache {
    type Client;

    fn cached(&self, key: &str) -> Result<Option<Arc<Self::Client>>, LlmClientCacheError>;
}

impl<Client: EvictableClient> ClientCache for LlmClientCache<Client> {
    type Client = Client;

    fn cached(&self, key: &str) -> Result<Option<Arc<Client>>, LlmClientCacheError> {
        self.get_cache(key)
    }
}

// The binder offers the lookup its caller owns; the proxy has no initialized SDK client to find, so it answers none
pub struct NoClientCache<Client> {
    _client: PhantomData<Client>,
}

impl<Client> Default for NoClientCache<Client> {
    fn default() -> Self {
        Self {
            _client: PhantomData,
        }
    }
}

impl<Client> ClientCache for NoClientCache<Client> {
    type Client = Client;

    fn cached(&self, _key: &str) -> Result<Option<Arc<Client>>, LlmClientCacheError> {
        Ok(None)
    }
}
