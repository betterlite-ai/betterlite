mod callbacks;
mod capture;
pub mod clients;
pub mod failure;
pub mod listing;
mod tests;
mod transport;

use std::sync::{Arc, OnceLock};

use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::proxy::base_builder;
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::mcp_preview::timeouts::{TimeoutError, Timeouts};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_mcp::mcp::upstream_client::UpstreamClients;
use tokio::sync::OnceCell;
use tokio::task::JoinError;
use tokio_util::sync::DropGuard;

use self::capture::ServerErrorCapture;
use self::listing::Listing;
use super::core::McpCore;
use super::tokens::McpTokens;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub enum UpstreamBuildError {
    #[error(transparent)]
    Policy(#[from] TlsPolicyError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error("MCP TLS validation task failed")]
    Validation(#[from] JoinError),
    #[error(transparent)]
    Redactor(#[from] RedactionError),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("the MCP OAuth token cache could not be built")]
    Cache(#[from] CacheError),
}

pub struct McpUpstream {
    pub runtime: Arc<SdkRuntime>,
    pub clients: Arc<UpstreamClients>,
    pub listing: Arc<Listing>,
    validation: OnceCell<Result<(), Arc<UpstreamBuildError>>>,
    transport: OnceLock<Arc<transport::Services>>,
    _shutdown: DropGuard,
}

impl McpUpstream {
    pub fn build(
        core: &McpCore,
        tokens: &McpTokens,
        state: &Arc<ServerState>,
    ) -> Result<Self, UpstreamBuildError> {
        let config = &state.config;
        let shared = &state.shared;
        let timeouts = Timeouts::try_from(&config.sections.mcp_tool_helpers)?;
        let tls = TlsPolicy::resolve(config, &shared.environment, None)?;
        let base = HttpBase {
            proxy: Arc::clone(&shared.http.policy),
            tls: tls.clone(),
        };
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        let capture = ServerErrorCapture {
            redactor: Arc::new(redactor.clone()),
        };
        let runtime = Arc::new(SdkRuntime::new(
            base,
            Arc::new(capture),
            shared.http.tracker.clone(),
            SDK_SHUTDOWN,
        ));
        let root = &config.sections.request_root_paths.server_root_path;
        let settings = clients::settings(core, shared, tls, timeouts.client, root);
        let clients = Arc::new(clients::build(
            tokens,
            shared,
            settings,
            Box::new(callbacks::Factory {
                state: Arc::downgrade(state),
                timeout: timeouts.client,
                tracker: shared.http.tracker.clone(),
            }),
        )?);
        let (fetcher, guard) = listing::fetcher(core, shared, &runtime);
        let listing = listing::build(core, &clients, fetcher, timeouts.listing, redactor);
        Ok(Self {
            runtime,
            clients,
            listing,
            validation: OnceCell::new(),
            transport: OnceLock::new(),
            _shutdown: guard,
        })
    }

    pub async fn validate_tls(&self) -> Result<(), Arc<UpstreamBuildError>> {
        self.validation
            .get_or_init(|| async {
                let tls = self.clients.settings.tls.clone();
                let tracker = &self.listing.fetcher.tracker;
                // Applying the policy opens the CA file, so keep it off the runtime workers.
                tracker
                    .spawn_blocking(move || apply_policy(base_builder(), &tls).map(drop))
                    .await
                    .map_err(UpstreamBuildError::from)
                    .and_then(|result| result.map_err(UpstreamBuildError::from))
                    .map_err(Arc::new)
            })
            .await
            .clone()
    }
}
