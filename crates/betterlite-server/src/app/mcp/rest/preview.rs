mod tests;

use std::io;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::cleanup::failure::Failure;
use betterlite_mcp::client::sdk_runtime::{handler::ServerRequestHandlers, runtime::SdkRuntime};
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::{
    client::SessionClient, error::SessionError, negotiate::ClientCapabilities,
};
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::mcp_preview::prepare::PreparedPreview;
use betterlite_mcp::outbound_credentials::resolver::UpstreamCredentialProvider;
use betterlite_mcp::request_context::{McpContext, legacy_callbacks::CallerCapture};
use betterlite_server_mcp::mcp::upstream_auth::stdio::build_stdio_env;
use betterlite_server_mcp::mcp::upstream_client::{
    Caller, ClientRequest, Services, Settings, UpstreamClients,
    ports::{AwsSigner, CallbackFactory},
};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use futures_util::future::BoxFuture;

use crate::api::mcp_preview_routes::runner::ClientFactory;
use crate::app::mcp::upstream::McpUpstream;

pub(super) struct PreviewFactory {
    pub(super) upstream: Arc<McpUpstream>,
    pub(super) registry: Arc<McpRegistry>,
}

impl ClientFactory for PreviewFactory {
    type Client = SessionClient<SdkRuntime>;

    async fn create(
        &self,
        request: PreparedPreview,
    ) -> Result<Self::Client, Failure<SessionError<SdkError>>> {
        let raw: Vec<_> = request.raw_headers.into_iter().collect();
        let mut input = ClientRequest {
            server: &request.server,
            mcp_auth_header: request.mcp_auth_header.as_ref(),
            extra_headers: request.extra_headers,
            stdio_env: build_stdio_env(&request.server, &raw),
            subject_token: None,
            caller: Caller {
                auth: None,
                raw_headers: &raw,
                client_ip: None,
                root_path: "",
            },
            protocol_override: request.server.fields.protocol_version,
        };
        let temporary = request
            .cred_provider
            .map(|provider| self.with_token(provider));
        let clients = temporary.as_ref().unwrap_or(&self.upstream.clients);
        let prepared = clients
            .create_client(&mut input, &mut McpContext::default())
            .await
            .map_err(|error| {
                let source = SdkError::Io(Arc::new(io::Error::other(error)));
                Failure::Error(Arc::new(SessionError::Runtime(Arc::new(source))))
            })?;
        let fetcher = &self.upstream.listing.fetcher;
        Ok(SessionClient {
            runtime: Arc::clone(&self.upstream.runtime),
            auth: prepared.auth,
            settings: prepared.settings,
            tracker: fetcher.tracker.clone(),
            caller_cancelled: fetcher.cancelled.clone(),
            last_initialize_instructions: None,
        })
    }
}

impl PreviewFactory {
    // A just-authorized preview must read its own token store, even for an existing server id.
    fn with_token(&self, credentials: UpstreamCredentialProvider) -> UpstreamClients {
        let live = &self.upstream.clients;
        let services = Services {
            credentials,
            discovery: Box::new(Arc::clone(&self.registry.slots)),
            legacy: Arc::clone(&live.services.legacy),
            callbacks: Box::new(SharedServices(Arc::clone(live))),
            signer: Arc::clone(&live.services.signer),
            aws: Box::new(SharedServices(Arc::clone(live))),
        };
        let settings = &live.settings;
        let preview = Settings {
            stdio: settings.stdio.clone(),
            npm_cache_dir: settings.npm_cache_dir.clone(),
            timeout: settings.timeout,
            environment: settings.environment.clone(),
            tls: settings.tls.clone(),
            client_version: settings.client_version.clone(),
            scalar_root_path: settings.scalar_root_path.clone(),
            proxy_base_url: settings.proxy_base_url.clone(),
        };
        UpstreamClients::new(services, preview, None, Arc::new(TokioClock))
    }
}

struct SharedServices(Arc<UpstreamClients>);

impl CallbackFactory for SharedServices {
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: ClientCapabilities,
    ) -> ServerRequestHandlers {
        self.0.services.callbacks.handlers(caller, enabled)
    }
}

impl AwsSigner for SharedServices {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        self.0.services.aws.signer(settings)
    }
}
