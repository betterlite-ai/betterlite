mod tests;

use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::request_context::allowlist::McpClientAllowlist;
use betterlite_mcp::rest_access::{acting::ActingPorts as _, error::RestAccessError};
use betterlite_mcp::toolset_scope::{ToolsetScope, ToolsetScopeError};
use betterlite_mcp::wire_compat::capabilities::{
    policy::advertised_versions, versions::SpecVersion,
};
use betterlite_server_mcp::mcp::gateway_server::OperationsPort;
use betterlite_server_mcp::mcp::ops_gateway::{
    context::OperationContext,
    dispatch::GatewayOperations,
    error::GatewayError,
    operation::{GatewayOperation, ProgressSink},
    results::GatewayResult,
};
use betterlite_server_mcp::mcp::request_admission::Admitted;
use betterlite_server_mcp::mcp::transport_checks::McpHttpError;
use betterlite_server_mcp::mcp::transport_checks::gates::allowlist_from_settings;
use betterlite_server_mcp::mcp::transport_handler::{
    AdmitRequest, TransportPorts, errors::Failure, shared::RequestFacts,
};
use betterlite_server_ops::app_setup::cors::cors_config;
use futures_util::FutureExt as _;
use http::request::Parts;

use super::{BackendLookup, BackendSlot, Ports, admission, mounted_backend};
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::{ServerState, auth_request_policy::RunningSettings};

pub struct ProdPorts {
    backend: Arc<BackendSlot>,
    pub(super) network: Arc<TrustedNetworkSettings>,
    pub(super) root: String,
    pub(super) http: ProxiedClient,
    settings: Arc<ProxySettingsStore>,
    committed: Arc<RunningSettings>,
    origins: Vec<String>,
}

impl ProdPorts {
    pub(super) fn new(state: &ServerState, backend: Arc<BackendSlot>) -> Self {
        let shared = &state.shared;
        let env = &shared.environment;
        let roots = &state.config.sections.request_root_paths;
        let cors = cors_config(
            env.get("LITELLM_CORS_ORIGINS").map(String::as_str),
            env.get("LITELLM_CORS_ALLOW_CREDENTIALS")
                .map(String::as_str),
        );
        Self {
            backend,
            network: Arc::clone(&state.trusted_network.settings),
            root: roots.server_root_path.clone(),
            http: shared.http.clone(),
            settings: Arc::clone(&shared.general_settings),
            committed: Arc::clone(&shared.config_sync.policy),
            origins: cors.origins,
        }
    }

    pub(super) fn tools(&self) -> Result<Arc<Ports>, McpHttpError> {
        mounted_backend(&self.backend).ok_or_else(|| McpHttpError {
            status: 503,
            detail: JsonValue::String("MCP services unavailable".to_owned()),
            headers: Vec::new(),
        })
    }

    fn read<T>(&self, read: fn(&SettingsStore) -> T) -> T {
        // A config update can own the async lock. Keep enforcing the last committed policy then.
        match self.settings.state.config.try_lock() {
            Ok(live) => read(&live.general_settings),
            Err(_busy) => read(&self.committed.general()),
        }
    }
}

fn versions(settings: &SettingsStore) -> Vec<SpecVersion> {
    let configured = settings
        .get("mcp_advertised_versions")
        .cloned()
        .map(serde_json::from_value::<Option<Vec<String>>>)
        .transpose();
    let Ok(values) = configured else {
        tracing::error!("Invalid MCP advertised versions");
        return Vec::new();
    };
    advertised_versions(values.flatten().as_deref())
        .inspect_err(|error| tracing::error!(%error))
        .unwrap_or_default()
}

impl TransportPorts for ProdPorts {
    type Operations = Operations;

    async fn admit(&self, request: AdmitRequest<'_>) -> Result<Admitted, Failure> {
        let tools = self.tools().map_err(Failure::Http)?;
        admission::admit(self, &tools, request).boxed().await
    }

    fn client_ip(&self, parts: &Parts) -> Option<String> {
        admission::client_ip(parts, &self.network)
    }

    fn request_facts(&self, parts: &Parts) -> RequestFacts {
        admission::facts(parts, &self.network, &self.root)
    }

    async fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        toolset_id: &str,
    ) -> Result<UserAPIKeyAuth, ToolsetScopeError> {
        let tools = self
            .tools()
            .map_err(|error| ToolsetScopeError::Port(error.detail.to_string()))?;
        tools
            .apply_toolset_scope(auth, toolset_id)
            .boxed()
            .await
            .map_err(|error| match error {
                RestAccessError::Http {
                    status: 403,
                    detail,
                } => ToolsetScopeError::Forbidden(detail.to_string()),
                RestAccessError::Http { .. } | RestAccessError::Port(_) => {
                    ToolsetScopeError::Port(error.to_string())
                }
            })
    }

    async fn toolset_server_ids(
        &self,
        toolset_id: &str,
    ) -> Result<BTreeSet<String>, ToolsetScopeError> {
        let tools = self
            .tools()
            .map_err(|error| ToolsetScopeError::Port(error.detail.to_string()))?;
        let data = tools
            .sources
            .snapshot()
            .boxed()
            .await
            .map_err(|error| ToolsetScopeError::Port(error.to_string()))?;
        let models = data.models();
        let view = &data.view(&models);
        let scope = ToolsetScope {
            acting: view,
            granted: view,
            permissions: view,
        };
        scope.toolset_server_ids(toolset_id).boxed().await
    }

    fn client_allowlist(&self) -> Option<McpClientAllowlist> {
        self.read(allowlist_from_settings)
    }

    fn cors_origins(&self) -> Vec<String> {
        self.origins.clone()
    }
    fn configured_versions(&self) -> Vec<SpecVersion> {
        self.read(versions)
    }

    fn operations(&self) -> Operations {
        Operations {
            backend: self
                .backend
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .map(Arc::clone),
            versions: self.configured_versions(),
        }
    }
}

pub struct Operations {
    backend: Option<Arc<BackendLookup>>,
    versions: Vec<SpecVersion>,
}

#[async_trait]
impl OperationsPort for Operations {
    async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
        host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError> {
        let tools = self
            .backend
            .as_ref()
            .and_then(|lookup| lookup())
            .ok_or_else(|| GatewayError::Other {
                error_type: "MCPError".to_owned(),
                message: "MCP services unavailable".to_owned(),
            })?;
        let mut operations = GatewayOperations::new(
            tools.as_ref(),
            self.versions.clone(),
            tools.mcp.core.registry.prefixes.clone(),
        );
        if let Some(callback) = host_progress {
            operations = operations.with_host_progress_callback(callback);
        }
        operations.execute(operation, context).boxed().await
    }
}
