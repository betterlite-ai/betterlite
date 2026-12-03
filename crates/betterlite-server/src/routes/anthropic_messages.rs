use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_core::api::messages_advisor::credentials::AdvisorUrlValidation;
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::settings::AdvisorSettings;
use betterlite_core::api::messages_advisor::sub_call::{
    AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use uuid::Uuid;

use crate::api::anthropic_messages_routes::errors::diagnostics::TracingDiagnostics;
use crate::api::anthropic_messages_routes::handler;
use crate::api::anthropic_messages_routes::hooks::PassThroughHooks;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{
    MessagesRouteParts, MessagesRouteServices, MessagesSettings,
};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;

use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::standalone::standalone_routing;
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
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
    // The advisor loop calls back into these two ports, so each slot is filled once both exist.
    let dispatch_slot: DispatchSlot = Arc::new(Mutex::new(None));
    let routing_slot: RoutingSlot = Arc::new(Mutex::new(None));
    let gateway = Arc::new(AdvisorGateway {
        dispatch: Arc::clone(&dispatch_slot),
        routing: Arc::clone(&routing_slot),
    });
    let validator = UrlValidator::new(
        SystemResolver,
        &state.config.sections.user_url_policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    let ids: AdvisorRequestIds = Arc::new(|| Uuid::new_v4().to_string());
    let advisor: Arc<dyn MessagesInterceptor> = Arc::new(AdvisorOrchestrationHandler::new(
        AdvisorSettings::from_config(&state.config),
        gateway,
        ids,
        Arc::new(validator),
    ));
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(vec![advisor]);
    let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
    let dispatch: Arc<dyn MessagesDispatch> =
        Arc::new(GatewayMessagesDispatch::new(state, interceptors, clock));
    install(&dispatch_slot, Arc::clone(&dispatch));
    let routing = if state.config.model_list.is_empty() {
        None
    } else {
        Some(standalone_routing(
            "anthropic_messages",
            Arc::clone(&state.executor),
            Arc::clone(&dispatch),
        ))
    };
    if let Some(active) = &routing {
        install(&routing_slot, Arc::clone(active));
    }
    (dispatch, routing)
}

type DispatchSlot = Arc<Mutex<Option<Arc<dyn MessagesDispatch>>>>;
type RoutingSlot = Arc<Mutex<Option<Arc<dyn MessagesRouting>>>>;

// The advisor loop's ways back into the messages entry: the public call and the proxy router.
struct AdvisorGateway {
    dispatch: DispatchSlot,
    routing: RoutingSlot,
}

#[async_trait]
impl AdvisorSubCalls for AdvisorGateway {
    fn serves(&self, model: &str) -> bool {
        let routing = self.routing.lock().ok().and_then(|slot| slot.clone());
        routing.is_some_and(|active| {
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

// The two entries a sub-call can take: the route's own dispatch or the proxy router.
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
        let encoded = serde_json::to_string(call).map_err(sub_call_json_error)?;
        let data: JsonMap = serde_json::from_str(&encoded).map_err(sub_call_json_error)?;
        let outcome = match path {
            SubCallPath::Dispatch => wired(&self.dispatch)?.dispatch(data).await,
            SubCallPath::Router => wired(&self.routing)?.anthropic_messages(data, false).await,
        }
        .map_err(sub_call_failure)?;
        response_json(outcome)
    }
}

fn install<T>(slot: &Mutex<Option<T>>, value: T) {
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(value);
    }
}

fn wired<T: Clone>(slot: &Mutex<Option<T>>) -> Result<T, MessagesExecuteError> {
    slot.lock()
        .ok()
        .and_then(|guard| guard.clone())
        .ok_or_else(|| {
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
        other => {
            let status = other.status();
            raised(status_class(Some(status)), other.to_string(), Some(status))
        }
    }
}

fn status_class(status: Option<u16>) -> &'static str {
    match status {
        Some(401_u16) => "authentication_error",
        Some(403_u16) => "permission_error",
        Some(429_u16) => "rate_limit_error",
        Some(code) if code < 500_u16 => "invalid_request_error",
        Some(_) | None => "internal_server_error",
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
            .map_err(sub_call_json_error),
        MessagesOutcome::Stream { .. } => Err(raised(
            "InternalServerError",
            "the messages sub-call answered with a stream".to_owned(),
            Some(500_u16),
        )),
    }
}

fn sub_call_json_error(error: serde_json::Error) -> MessagesExecuteError {
    raised(
        "InternalServerError",
        format!("the messages sub-call answered with invalid JSON: {error}"),
        Some(500_u16),
    )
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

#[cfg(test)]
mod advisor_gateway_tests {
    use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;

    use super::{status_class, sub_call_failure};
    use crate::messages_call::MessagesCallError;

    #[test]
    fn status_class_maps_http_status_families() {
        assert_eq!(status_class(Some(401_u16)), "authentication_error");
        assert_eq!(status_class(Some(403_u16)), "permission_error");
        assert_eq!(status_class(Some(429_u16)), "rate_limit_error");
        assert_eq!(status_class(Some(400_u16)), "invalid_request_error");
        assert_eq!(status_class(Some(500_u16)), "internal_server_error");
        assert_eq!(status_class(None), "internal_server_error");
    }

    #[test]
    fn sub_call_failure_uses_the_status_class_without_an_error_type() {
        let MessagesExecuteError::Raised(exception) = sub_call_failure(MessagesCallError::Blocked)
        else {
            panic!("a blocked model crosses the seam as a raised exception")
        };
        assert_eq!(exception.class, "permission_error");
        assert_eq!(exception.status, Some(403_u16));
    }
}
