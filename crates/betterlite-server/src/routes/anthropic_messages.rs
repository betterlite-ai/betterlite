use std::sync::Arc;

use axum::Router;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::api::anthropic_messages_routes::errors::diagnostics::TracingDiagnostics;
use crate::api::anthropic_messages_routes::handler;
use crate::api::anthropic_messages_routes::hooks::PassThroughHooks;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{
    MessagesRouteParts, MessagesRouteServices, MessagesSettings,
};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;

use crate::messages_call::outcome::{MessagesDispatch, MessagesRouting};
use crate::messages_call::standalone::standalone_routing;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call_step::{PreCall, PreCallSettings, PreCallStep};
use crate::shared_stream::generator::SharedStreamGenerator;
use crate::shared_stream::passthrough::PassThroughHooks as StreamPassThroughHooks;
use crate::state::ServerState;

use self::gateway::GatewayMessagesDispatch;

pub(crate) mod gateway;
mod tests;

// B10246 swaps the unbuilt dispatch, the routing and the pre-call step for their production ports here
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let config = &state.config;
    let (dispatch, routing) = dispatch_and_routing(state);
    let calls = MessagesCallSteps::new(
        "anthropic_messages",
        MessagesCallParts {
            dispatch,
            routing: routing.clone(),
            read_through: None,
            mock: config.sections.mock_testing_params,
            user_model: None,
        },
    );
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok().map(Arc::new);
    let generator =
        SharedStreamGenerator::<MessagesKey, StreamPassThroughHooks>::standalone(redactor);
    let parts = MessagesRouteParts {
        pre_call: pre_call_step(config),
        generator,
        calls,
        routing,
        hooks: Arc::new(PassThroughHooks),
    };
    let route_services = MessagesRouteServices::new(
        parts,
        MessagesSettings::from_config(config, Arc::new(TracingDiagnostics)),
    );
    handler::router(Arc::new(route_services))
}

fn dispatch_and_routing(
    state: &Arc<ServerState>,
) -> (Arc<dyn MessagesDispatch>, Option<Arc<dyn MessagesRouting>>) {
    // B987 puts the advisor interceptor in this slice; until then the route passes none
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(Vec::new());
    let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
    let dispatch: Arc<dyn MessagesDispatch> =
        Arc::new(GatewayMessagesDispatch::new(state, interceptors, clock));
    let routing = if state.config.model_list.is_empty() {
        None
    } else {
        Some(standalone_routing(
            "anthropic_messages",
            Arc::clone(&state.executor),
            Arc::clone(&dispatch),
        ))
    };
    (dispatch, routing)
}

fn pre_call_step(config: &Config) -> Arc<dyn PreCall<MessagesKey>> {
    Arc::new(PreCallStep::<MessagesKey>::standalone(PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults: ModelDefaults::default(),
    }))
}
