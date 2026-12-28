#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use rstest::rstest;

use super::deployments::RouterDeployments;
use super::factory::StateLoggingFactory;
use super::logging::ProxyFailureLogging;
use super::route_call_types::CatalogRouteCallTypes;
use super::runtime::failure_runtime;
use super::{FailureHookInputs, FailurePortsError, failure_hook};
use crate::alerting::bindings::install;
use crate::failure_hook::ports::{
    DeploymentCatalog as _, FailureLogging as _, LoggingFactory as _, RouteCallTypes as _,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const MODELS: &str = "model_list:\n  - {model_name: g, litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:9/v1'}, model_info: {id: dep-1}}\n";
const CHAT_ROUTE: &str = "/v1/chat/completions";

// the call id and total tokens of every failure event the registry handed this logger
#[derive(Default)]
pub(crate) struct SeenFailures {
    call_ids: Mutex<Vec<Option<String>>>,
    total_tokens: Mutex<Vec<i64>>,
}

impl SeenFailures {
    pub(crate) fn call_ids(&self) -> Vec<Option<String>> {
        self.call_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn total_tokens(&self) -> Vec<i64> {
        self.total_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CallbackLogger for SeenFailures {
    fn callback_name(&self) -> &'static str {
        "seen_failures"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.call_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.payload.litellm_call_id.clone());
        self.total_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.payload.total_tokens);
        Ok(())
    }
}

// a failure logger in the server's one registry, where B10376's startup puts the configured ones
pub(crate) fn record_failures(state: &ServerState) -> Arc<SeenFailures> {
    let seen = Arc::new(SeenFailures::default());
    let sink: Arc<dyn CallbackLogger> = Arc::<SeenFailures>::clone(&seen);
    let registered = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .register(
            CallbackIdentity {
                class_name: "SeenFailures".to_owned(),
                attributes: IndexMap::new(),
            },
            CallbackSink::Logger(sink),
            CallbackList::Failure,
        );
    assert_eq!(registered, Registration::Registered);
    seen
}

fn factory(state: &ServerState) -> StateLoggingFactory {
    StateLoggingFactory {
        runtime: Arc::new(failure_runtime(state).unwrap()),
    }
}

fn body(json: &str) -> JsonMap {
    serde_json::from_str(json).unwrap()
}

fn boom() -> ProxyHookError {
    ProxyHookError::Other("boom".to_owned())
}

#[tokio::test]
async fn failure_ports_catalog_reads_the_router_installed_later() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MODELS)
    .unwrap();
    let state = state_for(&config);
    let catalog = RouterDeployments::new(&state);
    assert!(catalog.get_model_list("g", None).is_empty());
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&config, false))
    );
    let listed = catalog.get_model_list("g", None);
    assert_eq!(listed.len(), 1);
    let deployment = listed.first().unwrap();
    assert_eq!(deployment.model, "openai/gpt-4o");
    assert_eq!(deployment.provider.as_deref(), Some("openai"));
    assert_eq!(
        deployment.model_info.get("id"),
        Some(&JsonValue::String("dep-1".to_owned()))
    );
    assert!(catalog.get_model_list("other", None).is_empty());
}

#[rstest]
#[case::chat(CHAT_ROUTE, Some(vec![CallType::Acompletion, CallType::Completion]))]
#[case::unknown("/not/a/litellm/route", None)]
fn failure_ports_route_call_types(#[case] route: &str, #[case] expected: Option<Vec<CallType>>) {
    let call_types = CatalogRouteCallTypes {
        catalog: RouteCatalog::parse(CATALOG).unwrap(),
    };
    assert_eq!(call_types.call_types_for(route), expected);
}

#[tokio::test]
async fn failure_ports_factory_logs_the_route_once() {
    let state = state_for(&empty_config());
    let seen = record_failures(&state);
    let request = body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#);
    let logging = factory(&state)
        .create_logging(CHAT_ROUTE, "call-new", &request)
        .unwrap();
    assert_eq!(logging.call_type().as_deref(), Some(CHAT_ROUTE));
    logging.async_failure_handler(&boom(), "").await;
    assert_eq!(seen.call_ids(), vec![Some("call-new".to_owned())]);
}

#[tokio::test]
async fn failure_ports_existing_state_keeps_its_call_id() {
    let state = state_for(&empty_config());
    let seen = record_failures(&state);
    let built = factory(&state);
    let existing = built
        .logging_state("acompletion", "call-existing", &JsonMap::new())
        .unwrap();
    let logging = ProxyFailureLogging {
        state: Arc::new(Mutex::new(existing)),
        runtime: Arc::clone(&built.runtime),
    };
    assert_eq!(logging.call_type().as_deref(), Some("acompletion"));
    logging.async_failure_handler(&boom(), "").await;
    assert_eq!(seen.call_ids(), vec![Some("call-existing".to_owned())]);
}

#[tokio::test]
async fn failure_ports_factory_refuses_a_numeric_session_id() {
    let state = state_for(&empty_config());
    let request = body(r#"{"model":"gpt-4o","litellm_session_id":5}"#);
    let refused = factory(&state)
        .create_logging(CHAT_ROUTE, "call-bad", &request)
        .err();
    assert_eq!(
        refused,
        Some(LoggingStateError::FieldType {
            field: "litellm_session_id"
        })
    );
}

#[tokio::test]
async fn failure_ports_hook_shares_the_installed_alerts() {
    let state = state_for(&empty_config());
    let missing = failure_hook(FailureHookInputs { state: &state }).err();
    assert!(matches!(missing, Some(FailurePortsError::NoAlerts)));
    install(&state).unwrap();
    let hook = failure_hook(FailureHookInputs { state: &state }).unwrap();
    let slot = state
        .virtual_key_auth
        .central_ports
        .installed_alerts()
        .unwrap();
    assert!(addr_eq(Arc::as_ptr(&hook.alerts), Arc::as_ptr(&slot)));
}
