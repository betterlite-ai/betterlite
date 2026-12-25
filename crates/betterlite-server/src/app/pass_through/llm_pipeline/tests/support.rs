use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::routes::tests::state_for;
use crate::state::ServerState;

pub(super) const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
pub(super) const SSE_HEADERS: [(&str, &str); 1] = [("content-type", "text/event-stream")];

// a server over the config, with no router installed yet
pub(super) fn configured(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

pub(super) fn installed(source: &str) -> Arc<ServerState> {
    let state = configured(source);
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    state
}

pub(super) fn upstream(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    serve(reply(status, headers, body), Duration::ZERO).unwrap()
}

// two hosted vLLM groups, each deployment at its own mock upstream
pub(super) fn two_deployments(primary: SocketAddr, backup: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: hosted_vllm/primary-model\n      api_base: http://{primary}/v1\n      api_key: deployment-key\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: hosted_vllm/backup-model\n      api_base: http://{backup}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

pub(super) fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

pub(super) fn budget_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "the key is over its budget".to_owned(),
        error_type: "budget_exceeded".to_owned(),
        param: None,
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// the B247 state the pre-call step hands the pipeline
pub(super) fn logging_state(init: &str) -> LoggingState {
    let parsed: LoggingInit = serde_json::from_str(init).unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        parsed,
        setup,
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap(),
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
pub(super) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(super) fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}
