use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::tls::Verification;
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::settings::{AdvisorFlag, AdvisorSettings};
use betterlite_core::api::messages_advisor::sub_call::{
    AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls, install, status_class, wired_port,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use crate::api::anthropic_messages_routes::errors::diagnostics::TracingDiagnostics;
use crate::api::anthropic_messages_routes::handler;
use crate::api::anthropic_messages_routes::state::{
    MessagesRouteParts, MessagesRouteServices, MessagesSettings,
};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;

use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::route_pre_call::MessagesStep;
use crate::app::inference::route_pre_call::messages_hooks::ProxyMessagesHooks;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::router_routing;
use crate::app::inference::shared_stream_ports::ProxyMessagesStreams;
use crate::app::inference::success_logging::SuccessExit;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallError, MessagesCallParts};
use crate::state::ServerState;

use self::gateway::GatewayMessagesDispatch;

pub(crate) mod gateway;
mod tests;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    match SuccessExit::for_server(state) {
        Ok(exit) => messages_router(state, exit),
        Err(error) => {
            tracing::error!(%error, "could not initialize messages logging");
            let unavailable = post(|| async { StatusCode::INTERNAL_SERVER_ERROR });
            Router::new()
                .route(handler::MESSAGES_PATH, unavailable.clone())
                .route(handler::GATEWAY_PATH, unavailable)
        }
    }
}

fn messages_router(state: &Arc<ServerState>, success: SuccessExit) -> Router {
    let config = &state.config;
    let (dispatch, routing) = dispatch_and_routing(state);
    let calls = MessagesCallParts {
        dispatch,
        routing,
        read_through: state.model_read_through.read_through.clone(),
        mock: config.sections.mock_testing_params,
        user_model: None,
    };
    let parts = MessagesRouteParts {
        success,
        pre_call: Arc::new(MessagesStep(pre_call_step(state))),
        streams: Arc::new(ProxyMessagesStreams {
            state: Arc::clone(state),
            redactor: Some(Arc::clone(&state.redactor)),
            ptu_cost_attribution: load_ptu_cost_flag(
                &state.shared.secrets,
                &state.shared.environment,
            ),
        }),
        calls,
        router_slot: Some(Arc::clone(&state.shared.router_views)),
        hooks: Arc::new(ProxyMessagesHooks {
            logging: Arc::clone(&state.shared.proxy_logging),
            tasks: state.shared.http.tracker.clone(),
        }),
    };
    let route_services = MessagesRouteServices::new(
        parts,
        MessagesSettings::from_config(config, Arc::new(TracingDiagnostics)),
    );
    handler::router(Arc::new(route_services))
}

fn advisor_policy(state: &ServerState) -> (AdvisorSettings, UrlValidator<SystemResolver>) {
    let (validator, verification) = state
        .shared
        .config_sync
        .runtime_overrides
        .user_url_validator(&state.config, &state.shared.environment);
    let mut settings = AdvisorSettings::from_config(&state.config);
    // Advisor sub-calls use the original hostname, so they cannot rely on address pinning.
    settings.tls_verification_disabled = AdvisorFlag(verification == Verification::Disabled);
    (settings, validator)
}

fn dispatch_and_routing(
    state: &Arc<ServerState>,
) -> (Arc<dyn MessagesDispatch>, Option<Arc<dyn MessagesRouting>>) {
    // The advisor loop calls back into these two ports, so each slot holds a weak reference.
    let dispatch_slot: DispatchSlot = Arc::new(Mutex::new(None));
    let routing_slot: RoutingSlot = Arc::new(Mutex::new(None));
    let gateway = Arc::new(AdvisorGateway {
        dispatch: Arc::clone(&dispatch_slot),
        routing: Arc::clone(&routing_slot),
    });
    let (settings, validator) = advisor_policy(state);
    let ids: AdvisorRequestIds = Arc::new(|| Uuid::new_v4().to_string());
    let advisor: Arc<dyn MessagesInterceptor> = Arc::new(AdvisorOrchestrationHandler {
        settings,
        transports: gateway,
        ids,
        url_validation: Arc::new(validator),
    });
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(vec![advisor]);
    let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
    let dispatch: Arc<dyn MessagesDispatch> =
        Arc::new(GatewayMessagesDispatch::new(state, interceptors, clock));
    install(&dispatch_slot, Arc::downgrade(&dispatch));
    let routing = messages_routing(state);
    if let Some(active) = &routing {
        install(&routing_slot, Arc::downgrade(active));
    }
    (dispatch, routing)
}

// B6021 sends the router's anthropic_messages call to B312's entry, which refreshes the headers of an adopted fallback
fn messages_routing(state: &Arc<ServerState>) -> Option<Arc<dyn MessagesRouting>> {
    match router_calls(state) {
        Ok(calls) => Some(router_routing(
            "anthropic_messages",
            Arc::clone(&state.shared.router),
            calls.generic,
        )),
        Err(error) => {
            tracing::warn!(%error, "the router calls did not build, so /v1/messages has no router");
            None
        }
    }
}

type DispatchSlot = Arc<Mutex<Option<Weak<dyn MessagesDispatch>>>>;
type RoutingSlot = Arc<Mutex<Option<Weak<dyn MessagesRouting>>>>;

struct AdvisorGateway {
    dispatch: DispatchSlot,
    routing: RoutingSlot,
}

#[async_trait]
impl AdvisorSubCalls for AdvisorGateway {
    // no in-scope test reaches this wiring; B10246 owns the route's tests
    #[cfg_attr(test, mutants::skip)]
    fn serves(&self, model: &str) -> bool {
        let router = wired_port(self.routing.as_ref());
        router.is_some_and(|active| {
            active.is_recognized_model(model) || active.has_default_or_pattern()
        })
    }

    async fn executor(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.send(&call, SubCallPath::Dispatch).await
    }

    async fn routed(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.send(&call, SubCallPath::Router).await
    }

    async fn direct(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.send(&call, SubCallPath::Dispatch).await
    }
}

enum SubCallPath {
    Dispatch,
    Router,
}

impl AdvisorGateway {
    async fn send(
        &self,
        call: &AdvisorSubCall<'_>,
        path: SubCallPath,
    ) -> Result<Json, MessagesExecuteError> {
        let encoded = serde_json::to_string(call).map_err(TransformError::from)?;
        let mut data: JsonMap = serde_json::from_str(&encoded).map_err(TransformError::from)?;
        if let Some(api_key) = call.api_key {
            // The transport edge: the protected key becomes wire text here and nowhere else.
            let exposed =
                serde_json::to_value(api_key.expose_secret()).map_err(TransformError::from)?;
            data.insert("api_key".to_owned(), exposed);
        }
        // an advisor sub-call is its own anthropic_messages call, so the outer request's state stays out of it
        let outcome = match path {
            SubCallPath::Dispatch => wired(&self.dispatch)?.dispatch(data, None).await,
            SubCallPath::Router => wired(&self.routing)?.route_call(data, false, None).await,
        }
        .map_err(sub_call_failure)?;
        response_json(outcome)
    }
}

fn wired<T>(slot: &Mutex<Option<Weak<T>>>) -> Result<Arc<T>, MessagesExecuteError>
where
    T: ?Sized,
{
    wired_port(slot).ok_or_else(|| {
        raised(
            "InternalServerError",
            "the messages dispatch is not wired yet".to_owned(),
            Some(500_u16),
        )
    })
}

fn sub_call_failure(error: MessagesCallError) -> MessagesExecuteError {
    match error {
        MessagesCallError::Call(failure) => {
            MessagesExecuteError::Raised(Box::new(RaisedException {
                class: failure
                    .error_type
                    .unwrap_or_else(|| status_class(failure.status).to_owned()),
                message: failure.message,
                status: failure.status,
                kind: None,
                param: failure.param,
                code: None,
            }))
        }
        other @ (MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig) => {
            let status = other.status();
            raised(status_class(Some(status)), other.to_string(), Some(status))
        }
    }
}

fn raised(class: &str, message: String, status: Option<u16>) -> MessagesExecuteError {
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class: class.to_owned(),
        message,
        status,
        kind: None,
        param: None,
        code: None,
    }))
}

fn response_json(outcome: MessagesOutcome) -> Result<Json, MessagesExecuteError> {
    match outcome {
        MessagesOutcome::Message { body, .. } => serde_json::to_string(&body)
            .and_then(|encoded| serde_json::from_str(&encoded))
            .map_err(TransformError::from)
            .map_err(MessagesExecuteError::from),
        MessagesOutcome::Stream { .. } => Err(raised(
            "InternalServerError",
            "the messages sub-call answered with a stream".to_owned(),
            Some(500_u16),
        )),
    }
}
