pub mod cache;
pub mod client;
pub mod invalidation;
pub mod key;
mod tests;

use self::cache::DiscoveryCache;
use self::client::{ClientFactory, Connection as _};
use self::invalidation::TokenInvalidation;
use self::key::{DiscoveryKey, discovery_key};
use crate::mcp::upstream_auth::{AuthError, stdio::build_stdio_env, tokens::obo_subject_token};
use crate::mcp::upstream_client::{ClientError, ClientRequest};
use betterlite_config::sections::mcp_discovery::Settings;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::credentials::CredentialError;
use betterlite_mcp::discovery_slots::clock::Clock;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_utils::{
    names::add_server_prefix_to_name,
    prefixes::{PrefixPolicy, get_server_prefix},
};
use secrecy::SecretString;
use std::sync::Arc;
use thiserror::Error;
use tokio::task::JoinError;
use url::Url;

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Session(#[from] SessionError<SdkError>),
    #[error("could not encode MCP discovery data")]
    Encoding(#[from] serde_json::Error),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error("MCP discovery task failed")]
    LocalTask(#[from] JoinError),
    #[error("invalid discovery cache entry")]
    InvalidEntry,
}
pub struct Lists {
    pub prompts: DiscoveryCache<Vec<Prompt>>,
    pub resources: DiscoveryCache<Vec<Resource>>,
    pub templates: DiscoveryCache<Vec<ResourceTemplate>>,
}
impl Lists {
    pub fn new(settings: &Settings, clock: Arc<dyn Clock>) -> Result<Self, DiscoveryError> {
        Ok(Self {
            prompts: DiscoveryCache::new(settings.ttl, Arc::clone(&clock))?,
            resources: DiscoveryCache::new(settings.ttl, Arc::clone(&clock))?,
            templates: DiscoveryCache::new(settings.ttl, clock)?,
        })
    }
    pub fn invalidate(&self, server_id: &str) {
        self.prompts.invalidate(server_id);
        self.resources.invalidate(server_id);
        self.templates.invalidate(server_id);
    }
    pub async fn invalidate_user_oauth<Store, Legacy>(
        &self,
        user: &str,
        server: &str,
        store: &Store,
        legacy: &Legacy,
    ) where
        Store: TokenInvalidation,
        Legacy: TokenInvalidation,
    {
        self.invalidate(server);
        if let Err(error) = store.invalidate(user, server).await {
            tracing::warn!(
                "Failed to invalidate cached MCP OAuth token for user={user} server={server}: {error}"
            );
        }
        if let Err(error) = legacy.invalidate(user, server).await {
            tracing::warn!(
                "Failed to drop legacy cached MCP OAuth token for user={user} server={server}: {error}"
            );
        }
    }
}
pub struct Discovery<Factory> {
    pub clients: Factory,
    pub lists: Lists,
    pub prefixes: PrefixPolicy,
}

macro_rules! listings {
    ($($method:ident, $cache:ident, $item:ty, $kind:literal, $label:literal;)*) => {
        impl<Factory> Discovery<Factory> where Factory: ClientFactory {
            $(pub async fn $method(&self, mut request: ClientRequest<'_>, context: &mut McpContext, add_prefix: bool) -> Vec<$item> {
                if self.clients.skip_blocked_stdio(request.server, $kind) { return Vec::new(); }
                let result = async {
                    let (key, client) = self.list_client(&mut request, context).await.map_err(Arc::new)?;
                    self.lists.$cache.get(key, async move { client.$method().await }).await
                }.await;
                match result {
                    Ok(mut items) => {
                        if add_prefix {
                            let prefix = get_server_prefix(request.server, &self.prefixes);
                            for item in &mut items { item.name = add_server_prefix_to_name(&item.name, &prefix, &self.prefixes.separator); }
                        }
                        tracing::info!("Successfully fetched {} {} from server {}", items.len(), concat!($kind, "s"), request.server.fields.name);
                        items
                    }
                    Err(error) => {
                        tracing::warn!("Failed to get {} from server {}: {error}", $label, request.server.fields.name);
                        Vec::new()
                    }
                }
            })*
        }
    };
}
listings! {
    list_prompts, prompts, Prompt, "prompt", "prompts";
    list_resources, resources, Resource, "resource", "resources";
    list_templates, templates, ResourceTemplate, "resource template", "resource_templates";
}
impl<Factory> Discovery<Factory>
where
    Factory: ClientFactory,
{
    async fn list_client(
        &self,
        request: &mut ClientRequest<'_>,
        context: &mut McpContext,
    ) -> Result<(DiscoveryKey, Factory::Client), DiscoveryError> {
        prepare(request)?;
        // Client creation consumes stdio overrides; the key describes the original caller inputs.
        let environment = request.stdio_env.clone();
        let subject = request.subject_token.clone();
        let headers = request.extra_headers.clone();
        let client = self.clients.create(request, context).await?;
        request.stdio_env = environment;
        request.subject_token = subject;
        request.extra_headers = headers;
        let fingerprint = client.fingerprint()?;
        Ok((discovery_key(request, Some(&fingerprint))?, client))
    }
}
macro_rules! details {
    ($($method:ident, $argument:ident: $input:ty, $output:ty;)*) => {
        impl<Factory> Discovery<Factory> where Factory: ClientFactory {
            $(pub async fn $method(
                &self,
                mut request: ClientRequest<'_>,
                context: &mut McpContext,
                $argument: $input,
            ) -> Result<$output, DiscoveryError> {
                tracing::info!(concat!(stringify!($method), "_from_server for {}..."), request.server.fields.name);
                prepare(&mut request)?;
                let mut client = self.clients.create(&mut request, context).await?;
                client.$method($argument).await
            })*
        }
    };
}
details! {
    get_prompt, params: GetPromptRequestParams, GetPromptResult;
    read_resource, url: Url, ReadResourceResult;
}
fn prepare(request: &mut ClientRequest<'_>) -> Result<(), DiscoveryError> {
    if let Some(headers) = &request.server.fields.static_headers {
        request.extra_headers.extend(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), SecretString::from(value.clone()))),
        );
    }
    request.stdio_env = build_stdio_env(request.server, request.caller.raw_headers);
    request.subject_token = obo_subject_token(
        request.server,
        request.caller.raw_headers,
        request.caller.auth,
    )?;
    Ok(())
}
