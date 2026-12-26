mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_mcp::server_health::ports::{
    AllowedServers, EnvVarCheck, SessionError, SessionProbe, SystemClock,
};
use betterlite_mcp::server_health::service::{HealthDeps, HealthService};
use betterlite_mcp::server_health::settings::HealthSettings;
use betterlite_mcp::server_health::spec_loader::OpenApiSpecLoader;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::upstream_client::environment::references_user_env;
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;
use tokio::time;
use tokio_util::sync::CancellationToken;

use super::http::HttpProbe;
use crate::state::shared::Shared;

pub type McpHealth = HealthService<
    HttpProbe,
    Sources,
    UserEnv,
    Sources,
    SystemClock,
    OpenApiSpecLoader<SystemResolver>,
>;

pub type SessionCheck = dyn for<'call> Fn(
        &'call MCPServer,
        Option<&'call BTreeMap<String, String>>,
        Duration,
    ) -> BoxFuture<'call, Result<Option<String>, SessionError>>
    + Send
    + Sync;

// Identity and the upstream runtime both need the core before they can supply these two ports.
#[derive(Clone, Default)]
pub struct Sources {
    pub allowed: Arc<OnceCell<Box<dyn AllowedServers>>>,
    pub sessions: Arc<OnceCell<Box<SessionCheck>>>,
    pub cancel: CancellationToken,
}

impl AllowedServers for Sources {
    fn allowed_server_ids(&self, auth: Option<&UserAPIKeyAuth>) -> Vec<String> {
        self.allowed
            .get()
            .map_or_else(Vec::new, |source| source.allowed_server_ids(auth))
    }
}

impl SessionProbe for Sources {
    async fn run_noop(
        &self,
        server: &MCPServer,
        static_headers: Option<&BTreeMap<String, String>>,
        timeout: Duration,
    ) -> Result<Option<String>, SessionError> {
        let session = self.sessions.get().ok_or(SessionError::Cancelled)?;
        time::timeout(timeout, session(server, static_headers, timeout))
            .await
            .map_err(|_elapsed| SessionError::Timeout)?
    }
}

pub struct UserEnv;

impl EnvVarCheck for UserEnv {
    fn references_per_user_env_var(&self, server: &MCPServer) -> bool {
        references_user_env(server)
    }
}

pub(super) fn service(shared: &Shared, sources: &Sources) -> Arc<McpHealth> {
    let registry = &shared.mcp_registry;
    let deps = HealthDeps {
        registry: Arc::clone(&registry.servers),
        probe: HttpProbe(shared.http.clone()),
        sessions: sources.clone(),
        env_vars: UserEnv,
        allowed: sources.clone(),
        clock: SystemClock::default(),
        specs: OpenApiSpecLoader {
            fetcher: registry.parts.spec_fetcher.clone(),
            client: Arc::clone(&registry.parts.client),
        },
        cancel: sources.cancel.clone(),
    };
    let settings = HealthSettings::from_lookup(&shared.environment);
    Arc::new(HealthService::new(deps, settings))
}
