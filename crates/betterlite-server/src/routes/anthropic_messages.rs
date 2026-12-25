use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use axum::Router;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::settings::AdvisorSettings;
use betterlite_core::api::messages_advisor::sub_call::{
    AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls, install, status_class, wired_port,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use secrecy::ExposeSecret as _;
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::api::anthropic_messages_routes::errors::diagnostics::TracingDiagnostics;
use crate::api::anthropic_messages_routes::handler;
use crate::api::anthropic_messages_routes::hooks::PassThroughHooks;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{
    MessagesRouteParts, MessagesRouteServices, MessagesSettings,
};
use crate::app::inference::success_logging::SuccessExit;
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;

use crate::messages_call::cached::MessagesCache;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::standalone::standalone_routing;
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call::step_port::PreCall;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::shared_stream::generator::SharedStreamGenerator;
use crate::shared_stream::passthrough::PassThroughHooks as StreamPassThroughHooks;
use crate::state::ServerState;
use crate::state::user_url_policy::live_policy;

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
    let generator = SharedStreamGenerator::<MessagesKey, StreamPassThroughHooks>::standalone(Some(
        Arc::clone(&state.redactor),
    ));
    let parts = MessagesRouteParts {
        pre_call: pre_call_step(config, Arc::clone(&state.redactor)),
        generator,
        calls,
        routing,
        hooks: Arc::new(PassThroughHooks),
        success: SuccessExit::for_server(state),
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
    // The advisor loop calls back into these two ports, so each slot holds a weak reference.
    let dispatch_slot: DispatchSlot = Arc::new(Mutex::new(None));
    let routing_slot: RoutingSlot = Arc::new(Mutex::new(None));
    let gateway = Arc::new(AdvisorGateway {
        dispatch: Arc::clone(&dispatch_slot),
        routing: Arc::clone(&routing_slot),
    });
    let urls = live_policy(&state.shared, &state.config);
    let validator = UrlValidator::live(SystemResolver, urls, &Verification::Enabled);
    let ids: AdvisorRequestIds = Arc::new(|| Uuid::new_v4().to_string());
    let advisor: Arc<dyn MessagesInterceptor> = Arc::new(AdvisorOrchestrationHandler {
        settings: AdvisorSettings::from_config(&state.config),
        transports: gateway,
        ids,
        url_validation: Arc::new(validator),
    });
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(vec![advisor]);
    let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
    let dispatch: Arc<dyn MessagesDispatch> =
        Arc::new(GatewayMessagesDispatch::new(state, interceptors, clock));
    install(&dispatch_slot, Arc::downgrade(&dispatch));
    let routing = if state.config.model_list.is_empty() {
        None
    } else {
        Some(cached_routing(state, &dispatch))
    };
    if let Some(active) = &routing {
        install(&routing_slot, Arc::downgrade(active));
    }
    (dispatch, routing)
}

// the router over the response cache step that every routed call looks up first
fn cached_routing(
    state: &Arc<ServerState>,
    dispatch: &Arc<dyn MessagesDispatch>,
) -> Arc<dyn MessagesRouting> {
    let cache = MessagesCache {
        slot: Arc::new(OnceCell::new()),
        server: Arc::clone(state),
    };
    let executor = Arc::clone(&state.executor);
    let shared = Arc::clone(dispatch);
    standalone_routing("anthropic_messages", executor, shared, Some(cache))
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

fn pre_call_step(config: &Config, redactor: Arc<Redactor>) -> Arc<dyn PreCall<MessagesKey>> {
    let settings = PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults: ModelDefaults::default(),
    };
    Arc::new(PreCallStep::<MessagesKey>::standalone(settings, redactor))
}
