use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_user_env_vars::error::UserEnvVarsError;
use betterlite_db::mcp_user_env_vars::ports::{UserEnvVarTable, UserEnvVarsTransactions};
use betterlite_db::mcp_user_env_vars::store::{UserEnvVars, UserEnvVarsStore};
use betterlite_http::aws_sources::NativeSources;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities as EnabledCallbacks;
use betterlite_mcp::discovery_slots::{DiscoverySlots, clock::Clock, error::DiscoveryUnavailable};
use betterlite_mcp::oauth_discovery::fetch::MetadataFetcher;
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_record::MCPServer;
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub trait Discovery: Send + Sync {
    fn resolve<'call>(
        &'call self,
        server: &'call MCPServer,
    ) -> Pin<Box<dyn Future<Output = Result<MCPServer, DiscoveryUnavailable>> + Send + 'call>>;
}

impl<F: MetadataFetcher + 'static, C: Clock + 'static> Discovery for Arc<DiscoverySlots<F, C>> {
    fn resolve<'call>(
        &'call self,
        server: &'call MCPServer,
    ) -> Pin<Box<dyn Future<Output = Result<MCPServer, DiscoveryUnavailable>> + Send + 'call>> {
        Box::pin(self.ensure_discovered(server))
    }
}

pub trait UserEnvReader: Send + Sync {
    fn read<'call>(
        &'call self,
        user_id: &'call str,
        server_id: &'call str,
    ) -> Pin<Box<dyn Future<Output = Result<UserEnvVars, UserEnvVarsError>> + Send + 'call>>;
}

impl<T, X, N, D> UserEnvReader for UserEnvVarsStore<T, X, N, D>
where
    T: UserEnvVarTable,
    X: UserEnvVarsTransactions,
    N: NonceSource + Send + Sync,
    D: SecretDiagnostics + Send + Sync,
{
    fn read<'call>(
        &'call self,
        user_id: &'call str,
        server_id: &'call str,
    ) -> Pin<Box<dyn Future<Output = Result<UserEnvVars, UserEnvVarsError>> + Send + 'call>> {
        Box::pin(self.get_user_env_vars(user_id, server_id))
    }
}

pub trait CallbackFactory: Send + Sync {
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: EnabledCallbacks,
    ) -> ServerRequestHandlers;
}

pub trait AwsSigner: Send + Sync {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> Pin<Box<dyn Future<Output = Result<McpSigV4Auth, McpSigV4Error>> + Send + '_>>;
}
impl AwsSigner for NativeSources {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> Pin<Box<dyn Future<Output = Result<McpSigV4Auth, McpSigV4Error>> + Send + '_>> {
        let sources = NativeSources {
            environment: self.environment.clone(),
            filesystem: self.filesystem.clone(),
            client: self.client.clone(),
            clock: self.clock.clone(),
            sleep: self.sleep.clone(),
            timeout: self.timeout,
        };
        Box::pin(McpSigV4Auth::new(settings, sources))
    }
}
