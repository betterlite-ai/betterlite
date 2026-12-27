mod callbacks;
mod capture;
pub mod clients;
pub mod failure;
pub mod listing;
mod tests;
mod transport;
use self::capture::ServerErrorCapture;
use self::listing::Listing;
use super::core::McpCore;
use super::tokens::McpTokens;
use crate::state::ServerState;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::proxy::base_builder;
use betterlite_http::tls::{TlsError, apply_policy};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::mcp_preview::timeouts::{TimeoutError, Timeouts};
use betterlite_server_mcp::mcp::upstream_client::UpstreamClients;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio::task::JoinError;
use tokio_util::sync::DropGuard;

#[derive(Debug, thiserror::Error)]
pub enum UpstreamBuildError {
    #[error(transparent)]
    Policy(#[from] TlsPolicyError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error("MCP TLS validation task failed")]
    Validation(#[from] JoinError),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("the MCP OAuth token cache could not be built")]
    Cache(#[from] CacheError),
}

pub struct McpUpstream {
    pub runtime: Arc<SdkRuntime>,
    pub clients: Arc<UpstreamClients>,
    pub listing: Arc<Listing>,
    pub lifecycle: Lifecycle,
}

pub struct Lifecycle {
    validation: OnceCell<Result<(), Arc<UpstreamBuildError>>>,
    transport: OnceCell<Arc<transport::Services>>,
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
        let capture = Arc::new(ServerErrorCapture {
            redactor: Arc::clone(&state.redactor),
        });
        let tracker = shared.http.tracker.clone();
        let runtime = Arc::new(SdkRuntime::new(base, capture, tracker, SDK_SHUTDOWN));
        let root = &config.sections.request_root_paths.server_root_path;
        let settings = clients::settings(core, shared, tls, timeouts.client, root);
        let callbacks = Box::new(callbacks::Factory {
            state: Arc::downgrade(state),
            timeout: timeouts.client,
            tracker: shared.http.tracker.clone(),
        });
        let clients = Arc::new(clients::build(tokens, shared, settings, callbacks)?);
        let (listing, guard) = listing::build(state, core, &clients, &runtime, timeouts.listing);
        Ok(Self {
            runtime,
            clients,
            listing,
            lifecycle: Lifecycle {
                validation: OnceCell::new(),
                transport: OnceCell::new(),
                _shutdown: guard,
            },
        })
    }

    pub async fn validate_tls(&self) -> Result<(), Arc<UpstreamBuildError>> {
        self.lifecycle
            .validation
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
