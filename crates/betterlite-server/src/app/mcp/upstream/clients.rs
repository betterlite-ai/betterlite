use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::tls::TlsPolicy;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp_user_env_vars::{
    error::UserEnvVarsError, postgres::postgres_user_env_vars_store, store::UserEnvVars,
};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::aws_sources::NativeSources;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sessions::environment::{SAFE_STDIO_KEYS, SDK_DEFAULT_KEYS};
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::{OsNonces, diagnostics::TracingDiagnostics};
use betterlite_server_mcp::mcp::oauth_caches::MCPOAuth2TokenCache;
use betterlite_server_mcp::mcp::outbound_credentials::{
    SystemWallClock, client_credentials::token_post::HttpGrantPost,
};
use betterlite_server_mcp::mcp::upstream_client::{
    Services, Settings, UpstreamClients,
    ports::{AwsSigner, CallbackFactory, UserEnvReader},
};
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use crate::app::mcp::core::McpCore;
use crate::app::mcp::tokens::McpTokens;
use crate::state::shared::Shared;

const LITELLM_VERSION: &str = "1.105.1";

pub type CallbackSlot = Arc<OnceCell<Box<dyn CallbackFactory>>>;

// Callback handlers can depend on the area that creates the clients.
struct Callbacks(CallbackSlot);

impl CallbackFactory for Callbacks {
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: ClientCapabilities,
    ) -> ServerRequestHandlers {
        self.0
            .get()
            .map_or_else(ServerRequestHandlers::default, |factory| {
                factory.handlers(caller, enabled)
            })
    }
}

struct Signer(Arc<NativeSources>);

impl AwsSigner for Signer {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        self.0.signer(settings)
    }
}

struct UserVariables {
    stores: RoutedStores,
    cipher: Arc<DbCipher>,
}

impl UserEnvReader for UserVariables {
    fn read<'call>(
        &'call self,
        user_id: &'call str,
        server_id: &'call str,
    ) -> BoxFuture<'call, Result<UserEnvVars, UserEnvVarsError>> {
        Box::pin(async move {
            let store = postgres_user_env_vars_store(
                Some(self.stores.client()),
                redis_config_change_publisher(None),
                DbCipher {
                    settings: self.cipher.settings.clone(),
                    nonces: OsNonces,
                    diagnostics: TracingDiagnostics,
                },
            )?;
            store.get_user_env_vars(user_id, server_id).await
        })
    }
}

// Services owns its provider by value. Share all seven collaborators, including the exchange cache.
fn credentials(tokens: &McpTokens) -> UpstreamCredentialProvider {
    let source = &tokens.resolver.collaborators;
    UpstreamCredentialProvider {
        collaborators: Collaborators {
            wall_clock: Arc::clone(&source.wall_clock),
            oauth_token_store: Arc::clone(&source.oauth_token_store),
            token_exchanger: Arc::clone(&source.token_exchanger),
            token_endpoint: Arc::clone(&source.token_endpoint),
            exchanged_tokens: Arc::clone(&source.exchanged_tokens),
            client_credentials_source: Arc::clone(&source.client_credentials_source),
            sso_assertion_store: Arc::clone(&source.sso_assertion_store),
        },
    }
}

pub(super) fn settings(
    core: &McpCore,
    shared: &Shared,
    tls: TlsPolicy,
    timeout: Duration,
    root: &str,
) -> Settings {
    let npm_cache_dir = shared
        .environment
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
            .filter_map(|key| shared.environment.get_key_value(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        tls,
        client_version: LITELLM_VERSION.to_owned(),
        scalar_root_path: root.to_owned(),
        proxy_base_url: core.settings.proxy_base_url.clone(),
    }
}

pub(super) fn build(
    tokens: &McpTokens,
    shared: &Shared,
    settings: Settings,
    callbacks: CallbackSlot,
) -> Result<UpstreamClients, CacheError> {
    let grant = HttpGrantPost {
        client: Arc::new(shared.http.clone()),
        deadline: shared.http.limits.read_timeout,
    };
    let services = Services {
        credentials: credentials(tokens),
        discovery: Box::new(Arc::clone(&shared.mcp_registry.slots)),
        legacy: Arc::new(MCPOAuth2TokenCache::new(
            Arc::new(grant),
            Arc::new(SystemWallClock),
        )?),
        callbacks: Box::new(Callbacks(callbacks)),
        signer: Arc::clone(&shared.jwt_signer),
        aws: Box::new(Signer(Arc::clone(&shared.aws_credentials.native))),
    };
    let reader = tokens
        .credentials
        .stores
        .as_ref()
        .map(|stores| -> Arc<dyn UserEnvReader> {
            Arc::new(UserVariables {
                stores: stores.clone(),
                cipher: Arc::clone(&tokens.credentials.cipher),
            })
        });
    Ok(UpstreamClients::new(
        services,
        settings,
        reader,
        Arc::new(TokioClock),
    ))
}
