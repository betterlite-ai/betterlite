use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_headers::mode::flags;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_server_passthrough::pass_through_credentials::shared::SharedEndpointRouter;
use betterlite_server_passthrough::passthrough_common_routes::ports::CallerHeaderSettings;
use betterlite_server_passthrough::passthrough_common_routes::router::CommonRoutesDeps;
use betterlite_server_passthrough::passthrough_nvidia_relay::{ModelListPort, NvidiaRouteDeps};
use betterlite_server_passthrough::passthrough_openai_routes::router::OpenAiRouterDeps;

use super::factory::{FactoryRoutes, RouteHelpers};
use super::nvidia::{NimBody, NimModels, NimRelay};
use super::sockets::SocketRoutes;
use crate::app::pass_through::ports::live::LiveModelAdapter;
use crate::app::pass_through::ports::router::AllowlistAdapter;
use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::app::pass_through::routes::deps::{PassThroughState, RequestRoutes};
use crate::app::pass_through::routes::sockets::SocketPorts;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

#[must_use]
pub fn common_deps(ps: &PassThroughState) -> CommonRoutesDeps {
    let routes: Arc<dyn PassThroughRoutes> = Arc::<RequestRoutes>::clone(&ps.routes);
    let factory = Arc::new(FactoryRoutes { routes });
    let router = Arc::clone(&ps.registries.credentials);
    let secrets = router
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    CommonRoutesDeps {
        handler: Arc::<FactoryRoutes>::clone(&factory),
        gemini_handler: factory,
        key_auth: Arc::<KeyAuthAdapter>::clone(&ps.ports.key_auth),
        target_url: Arc::new(RouteHelpers),
        streaming: Arc::new(RouteHelpers),
        credentials: Arc::new(SharedEndpointRouter { router, secrets }),
        cursor_credentials: ps.config.sections.credential_list.credentials.clone(),
        caller_headers: caller_headers(&ps.config),
    }
}

// _operator_configured_caller_key_header_names reads litellm_key_header_name and each pass-through endpoint's headers
#[must_use]
pub fn caller_headers(config: &Config) -> CallerHeaderSettings {
    let auth = &config.sections.auth_headers;
    let endpoint_headers = auth
        .pass_through_endpoints
        .iter()
        .flatten()
        .filter_map(|endpoint| endpoint.headers.as_ref())
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                .collect()
        })
        .collect();
    CallerHeaderSettings {
        master_key: config.general_settings.master_key.clone(),
        auth_mode: flags(auth),
        custom_auth_configured: config.sections.custom_auth.callable.is_some(),
        litellm_key_header_name: auth.custom_key_header_name.clone(),
        endpoint_headers,
    }
}

// SocketPorts serves the upgrade, so the relay finds the session it registered
#[must_use]
pub fn openai_deps(ps: &PassThroughState, common: &CommonRoutesDeps) -> OpenAiRouterDeps {
    OpenAiRouterDeps {
        handler: Arc::clone(&common.handler),
        credentials: Arc::clone(&common.credentials),
        sockets: Arc::<SocketPorts>::clone(&ps.sockets),
        relay: Arc::clone(&ps.relay),
        allowlists: Arc::<AllowlistAdapter>::clone(&ps.ports.allowlists),
        settings: ps.config.sections.passthrough_websocket.clone(),
    }
}

// llm_router is None while no router is installed, and then every NVIDIA NIM call answers the 400 rejection
#[must_use]
pub fn nvidia_deps(ps: &PassThroughState) -> NvidiaRouteDeps {
    let live = LiveModelAdapter {
        views: Arc::clone(&ps.pipeline.processor.processor.views.views),
    };
    let models: Arc<dyn ModelListPort> = Arc::new(NimModels { live });
    let hop = ps.pipeline.router_hop.as_ref().map(Arc::clone);
    NvidiaRouteDeps {
        router: hop.is_some().then_some(models),
        body: Arc::new(NimBody),
        relay: Arc::new(NimRelay { hop }),
        ping_interval_seconds: ps
            .config
            .sections
            .assistant_keepalive
            .sse_keepalive_ping_interval_seconds
            .clone(),
    }
}

#[must_use]
pub fn socket_routes(ps: &PassThroughState, common: Arc<CommonRoutesDeps>) -> SocketRoutes {
    SocketRoutes {
        common,
        sockets: Arc::<SocketPorts>::clone(&ps.sockets),
        relay: Arc::clone(&ps.relay),
        allowlists: Arc::<AllowlistAdapter>::clone(&ps.ports.allowlists),
        settings: ps.config.sections.passthrough_websocket.clone(),
        catalog: Arc::clone(&ps.model_cost),
    }
}
