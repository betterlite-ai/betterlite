use super::{McpCore, McpTokens, callbacks::Factory};
use crate::app::mcp::tokens::per_user::Credentials;
use crate::routes::team_create::engine::fresh_cipher;
use crate::state::ServerState;
use betterlite_config::tls::TlsPolicy;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp_user_env_vars::{
    error::UserEnvVarsError, postgres::postgres_user_env_vars_store, store::UserEnvVars,
};
use betterlite_http::aws_sources::NativeSources;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::sessions::environment::{SAFE_STDIO_KEYS, SDK_DEFAULT_KEYS};
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp::oauth_caches::MCPOAuth2TokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::{
    SystemWallClock, client_credentials::token_post::HttpGrantPost,
};
use betterlite_server_mcp::mcp::upstream_client::{
    Services, Settings, UpstreamClients,
    ports::{AwsSigner, UserEnvReader},
};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

const LITELLM_VERSION: &str = "1.105.1";

struct Signer(Arc<NativeSources>);

impl AwsSigner for Signer {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        self.0.signer(settings)
    }
}
impl UserEnvReader for Credentials {
    fn read<'call>(
        &'call self,
        user_id: &'call str,
        server_id: &'call str,
    ) -> BoxFuture<'call, Result<UserEnvVars, UserEnvVarsError>> {
        Box::pin(async move {
            let store = postgres_user_env_vars_store(
                self.stores.as_ref().map(RoutedStores::client),
                redis_config_change_publisher(None),
                fresh_cipher(&self.cipher.settings),
            )?;
            store.get_user_env_vars(user_id, server_id).await
        })
    }
}

fn settings(core: &McpCore, state: &ServerState, tls: TlsPolicy, timeout: Duration) -> Settings {
    let env = &state.shared.environment;
    let paths = &state.config.sections.request_root_paths;
    let npm_cache_dir = env
        .get("MCP_NPM_CACHE_DIR")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| "/tmp/.npm_mcp_cache".to_owned());
    Settings {
        stdio: core.payload.stdio.clone(),
        npm_cache_dir,
        timeout,
        environment: SAFE_STDIO_KEYS
            .into_iter()
            .chain(SDK_DEFAULT_KEYS)
            .filter_map(|key| env.get_key_value(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        tls,
        client_version: LITELLM_VERSION.to_owned(),
        scalar_root_path: paths.server_root_path.clone(),
        proxy_base_url: core.settings.proxy_base_url.clone(),
    }
}

pub(super) fn build(
    core: &McpCore,
    tokens: &McpTokens,
    state: &Arc<ServerState>,
    tls: TlsPolicy,
    timeout: Duration,
) -> Result<UpstreamClients, CacheError> {
    let shared = &state.shared;
    let config = settings(core, state, tls, timeout);
    let grant = Arc::new(HttpGrantPost {
        client: Arc::new(shared.http.clone()),
        deadline: shared.http.limits.read_timeout,
    });
    let legacy = MCPOAuth2TokenCache::new(grant, Arc::new(SystemWallClock))?;
    // Services owns its provider by value. Share the gateway's stores and exchange cache.
    let resolver = &tokens.resolver.collaborators;
    let collaborators = Collaborators {
        wall_clock: Arc::clone(&resolver.wall_clock),
        oauth_token_store: Arc::clone(&resolver.oauth_token_store),
        token_exchanger: Arc::clone(&resolver.token_exchanger),
        token_endpoint: Arc::clone(&resolver.token_endpoint),
        exchanged_tokens: Arc::clone(&resolver.exchanged_tokens),
        client_credentials_source: Arc::clone(&resolver.client_credentials_source),
        sso_assertion_store: Arc::clone(&resolver.sso_assertion_store),
    };
    let services = Services {
        credentials: UpstreamCredentialProvider { collaborators },
        discovery: Box::new(Arc::clone(&shared.mcp_registry.slots)),
        legacy: Arc::new(legacy),
        callbacks: Box::new(Factory {
            state: Arc::downgrade(state),
            timeout,
            tracker: shared.http.tracker.clone(),
        }),
        signer: Arc::clone(&shared.jwt_signer),
        aws: Box::new(Signer(Arc::clone(&shared.aws_credentials.native))),
    };
    let source = &tokens.credentials;
    let shared_reader: Arc<dyn UserEnvReader> = Arc::<Credentials>::clone(source);
    let reader = source.stores.as_ref().map(|_| shared_reader);
    let clock = Arc::new(TokioClock);
    Ok(UpstreamClients::new(services, config, reader, clock))
}
