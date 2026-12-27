mod checks;
mod completion;
mod elicitation;
mod headers;
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::sdk_runtime::handler::{SamplingRequest, ServerRequestHandlers};
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities as EnabledCallbacks;
use betterlite_mcp::request_context::legacy_callbacks::{
    CallerCapture, SamplingCall, SamplingHandler,
};
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::sampling_handler::entry::handle_create_message;
use betterlite_server_mcp::mcp::sampling_handler::params::CreateMessageRequestParams;
use betterlite_server_mcp::mcp::sampling_handler::wiring::{
    SamplingAccess, SamplingCatalog, SamplingContext, SamplingWiring,
};
use betterlite_server_mcp::mcp::upstream_client::{
    callbacks::LegacyCallbacks, ports::CallbackFactory,
};
use rmcp::model::{ErrorCode, ErrorData};
use tokio_util::task::TaskTracker;

use super::transport::Target;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::shared_stores;

pub(super) struct Factory {
    pub(super) state: Weak<ServerState>,
    pub(super) timeout: Duration,
    pub(super) tracker: TaskTracker,
}

impl CallbackFactory for Factory {
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: EnabledCallbacks,
    ) -> ServerRequestHandlers {
        LegacyCallbacks {
            sampling: Sampling(Weak::clone(&self.state)),
            elicitation: Arc::new(elicitation::capture(self.timeout, &self.tracker)),
        }
        .handlers(caller, enabled)
    }
}

#[derive(Clone)]
struct Sampling(Weak<ServerState>);

impl SamplingHandler<UserAPIKeyAuth> for Sampling {
    type Context = ();
    type Params = SamplingRequest;
    type Response = Result<SamplingResponse, ErrorData>;

    fn handle<'handler, 'call>(
        &'handler self,
        call: SamplingCall<'call, UserAPIKeyAuth, (), SamplingRequest>,
    ) -> impl Future<Output = Self::Response> + Send + 'handler + 'call {
        let state = self.0.upgrade();
        let caller = call.caller.clone();
        let params = call.params.clone();
        async move {
            let server =
                state.ok_or_else(|| ErrorData::internal_error("MCP gateway stopped", None))?;
            let input = CreateMessageRequestParams {
                messages: params.messages,
                model_preferences: params.model_preferences,
                system_prompt: params.system_prompt,
                temperature: params.temperature.map(f64::from),
                max_tokens: i64::from(params.max_tokens),
                stop_sequences: params.stop_sequences,
                metadata: convert(&params.metadata)
                    .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?,
                tools: params.tools,
                tool_choice: params.tool_choice,
            };
            let gateway = Gateway::new(server, caller).await?;
            Box::pin(gateway.run(&input)).await
        }
    }
}

struct Gateway {
    state: Arc<ServerState>,
    ports: Arc<CentralPorts>,
    caller: Option<UserAPIKeyAuth>,
    headers: Vec<(String, String)>,
    exclusions: Vec<String>,
    client_ip: Option<String>,
    target: OnceLock<Arc<Target>>,
}

impl Gateway {
    async fn new(
        state: Arc<ServerState>,
        caller: CallerCapture<UserAPIKeyAuth>,
    ) -> Result<Self, ErrorData> {
        let slot = &state.virtual_key_auth.central_ports;
        let stores = || shared_stores(&state.shared);
        let ports = slot
            .install(&state, stores, &state.auth_key_lookup.tasks)
            .ok_or_else(|| ErrorData::internal_error("MCP sampling checks unavailable", None))?;
        let headers = caller.raw_headers.into_iter().flatten().collect::<Vec<_>>();
        let exclusions = headers::exclusions(&state, &headers).await;
        Ok(Self {
            state,
            ports,
            caller: caller.user_api_key_auth,
            headers,
            exclusions,
            client_ip: caller.client_ip,
            target: OnceLock::new(),
        })
    }

    async fn run(
        &self,
        params: &CreateMessageRequestParams,
    ) -> Result<SamplingResponse, ErrorData> {
        let services = &self.ports.collaborators;
        let models = ModelAccessContext {
            view: Some(services.view.as_ref()),
            global_model_aliases: &services.global_model_aliases,
            compaction: None,
            provider: services.provider.as_ref(),
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        };
        let admission = self.ports.member_checks.admission(&models);
        let catalog = Catalog::load(&self.state);
        let routes = self.state.virtual_key_routes.registry_snapshot();
        let wiring = SamplingWiring {
            catalog: catalog.for_sampling(&self.state),
            access: SamplingAccess {
                context: &models,
                teams: Some(&self.ports.team_lookup),
                entities: Some(self),
                admission: Some(&admission),
            },
            budget: self,
            pipeline: self,
            route_registry: &routes,
            route_exclusions: &self.exclusions,
        };
        let context = SamplingContext {
            raw_headers: Some(&self.headers),
            client_ip: self.client_ip.as_deref(),
        };
        handle_create_message(&wiring, &context, params, self.caller.as_ref())
            .await
            .map_err(|error| ErrorData::new(ErrorCode(0), error.message, None))
    }
}

struct Catalog {
    names: Vec<String>,
    info: BTreeMap<String, ModelInfo>,
}

impl Catalog {
    fn for_sampling<'names>(&'names self, state: &'names ServerState) -> SamplingCatalog<'names> {
        let settings = &state.config.sections.mcp_tool_helpers;
        let default_model = settings.default_sampling_model.as_deref();
        SamplingCatalog {
            router_model_names: &self.names,
            model_list_names: &[],
            model_info: &self.info,
            default_model,
            fallback_sampling_model: default_model,
        }
    }

    fn load(state: &ServerState) -> Self {
        let router = state.shared.router.get();
        let mut names = Vec::new();
        if let Some(active) = &router {
            let snapshot = active.catalog_snapshot();
            let queries = active.catalog_queries(&snapshot);
            names = queries.lookup.get_model_names(None).unwrap_or_default();
        }
        if names.is_empty() {
            let configured = &state.config.model_list;
            names.extend(configured.iter().map(|row| row.model_name.clone()));
        }
        let costs = state.cost_service.service.as_ref().ok();
        let info = names
            .iter()
            .filter_map(|name| {
                let model = router
                    .as_ref()
                    .and_then(|installed| installed.model_info(name, None))
                    .and_then(|row| convert(&row).ok())
                    .or_else(|| {
                        let raw = costs?.lookup.resolved(name, None)?;
                        serde_json::from_str(raw.get()).ok()
                    })?;
                Some((name.clone(), model))
            })
            .collect();
        Self { names, info }
    }
}
