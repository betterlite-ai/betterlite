mod checks;
mod completion;
mod headers;
mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::{Arc, Weak};

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::sdk_runtime::handler::SamplingRequest;
use betterlite_mcp::request_context::elicitation::{
    DownstreamElicitSession, ElicitRequestParams, ElicitResult,
};
use betterlite_mcp::request_context::legacy_callbacks::{
    CallerCapture, CapturedElicitation, SamplingCall, SamplingHandler,
};
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_server_mcp::mcp::sampling_handler::entry::handle_create_message;
use betterlite_server_mcp::mcp::sampling_handler::params::CreateMessageRequestParams;
use betterlite_server_mcp::mcp::sampling_handler::wiring::{
    SamplingAccess, SamplingCatalog, SamplingContext, SamplingWiring,
};
use betterlite_server_mcp::mcp::upstream_client::{
    callbacks::LegacyCallbacks, ports::CallbackFactory,
};
use rmcp::model::{ErrorCode, ErrorData};

use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::shared_stores;

// A process-wide listing has no downstream MCP session. The legacy responder declines in that case.
enum NoPeer {}

impl DownstreamElicitSession for NoPeer {
    type Error = Infallible;

    async fn elicit(&self, _params: &ElicitRequestParams) -> Result<ElicitResult, Self::Error> {
        match *self {}
    }
}

#[derive(Clone)]
struct Sampling(Weak<ServerState>);

pub(super) fn factory(state: &Arc<ServerState>) -> Box<dyn CallbackFactory> {
    Box::new(LegacyCallbacks {
        sampling: Sampling(Arc::downgrade(state)),
        elicitation: Arc::new(CapturedElicitation::<NoPeer> {
            session: None,
            capabilities: None,
        }),
    })
}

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
            let input = convert(params)
                .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
            let gateway = Gateway::new(server, caller).await?;
            let context = SamplingContext {
                raw_headers: Some(&gateway.headers),
                client_ip: gateway.client_ip.as_deref(),
            };
            Box::pin(gateway.run(&context, &input)).await
        }
    }
}

fn convert(request: SamplingRequest) -> Result<CreateMessageRequestParams, serde_json::Error> {
    let metadata = request
        .metadata
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()?;
    Ok(CreateMessageRequestParams {
        messages: request.messages,
        model_preferences: request.model_preferences,
        system_prompt: request.system_prompt,
        temperature: request.temperature.map(f64::from),
        max_tokens: i64::from(request.max_tokens),
        stop_sequences: request.stop_sequences,
        metadata: metadata
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?,
        tools: request.tools,
        tool_choice: request.tool_choice,
    })
}

struct Gateway {
    state: Arc<ServerState>,
    ports: Arc<CentralPorts>,
    caller: Option<UserAPIKeyAuth>,
    headers: Vec<(String, String)>,
    exclusions: Vec<String>,
    client_ip: Option<String>,
}

impl Gateway {
    async fn new(
        state: Arc<ServerState>,
        caller: CallerCapture<UserAPIKeyAuth>,
    ) -> Result<Self, ErrorData> {
        let ports = state
            .virtual_key_auth
            .central_ports
            .install(
                &state,
                || shared_stores(&state.shared),
                &state.auth_key_lookup.tasks,
            )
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
        })
    }
    async fn run(
        &self,
        context: &SamplingContext<'_>,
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
        handle_create_message(&wiring, context, params, self.caller.as_ref())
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
        let default_model = state
            .shared
            .proxy_config
            .litellm_settings
            .get("default_mcp_sampling_model")
            .and_then(JsonValue::as_str);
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
        let mut names = router
            .as_ref()
            .and_then(|installed| {
                let snapshot = installed.catalog_snapshot();
                installed
                    .catalog_queries(&snapshot)
                    .lookup
                    .get_model_names(None)
                    .ok()
            })
            .unwrap_or_default();
        if names.is_empty() {
            names.extend(
                state
                    .config
                    .model_list
                    .iter()
                    .map(|row| row.model_name.clone()),
            );
        }
        let costs = state.cost_service.service.as_ref().ok();
        let info = names
            .iter()
            .filter_map(|name| {
                let model = router
                    .as_ref()
                    .and_then(|installed| installed.model_info(name, None))
                    .and_then(|row| serde_json::to_vec(&row).ok())
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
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
