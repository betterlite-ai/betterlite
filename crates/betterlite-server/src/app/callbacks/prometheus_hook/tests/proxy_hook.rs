use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use crate::api::anthropic_messages_routes::tests::support::config;
use crate::app::callbacks::hooks::{configured, hook_for};
use crate::app::callbacks::prometheus_hook::proxy_hook::PrometheusProxyHook;
use crate::guardrails::callback_caps::errors::{
    ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::{FailureReply, HookOverrides, ProxyCallback as _};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const PROMETHEUS_CALLBACKS: &str = "litellm_settings:\n  callbacks: [prometheus]\n";
const PROXY_FAILED: &str = "litellm_proxy_failed_requests_metric";

fn proxy_hook(state: &ServerState) -> PrometheusProxyHook {
    PrometheusProxyHook {
        hooks: state.callback_loggers.prometheus().unwrap(),
    }
}

fn failed_label(state: &ServerState, name: &str) -> String {
    let collector = state.shared.prometheus_registry.get(PROXY_FAILED).unwrap();
    let position = collector
        .description
        .label_names
        .iter()
        .position(|label| label == name)
        .unwrap();
    let series = collector.series_in_use_order();
    let (values, _sample) = series.first().unwrap();
    values[position].clone()
}

#[tokio::test]
async fn the_hook_overrides_only_the_two_post_call_hooks() {
    let state = state_for(&config(PROMETHEUS_CALLBACKS));
    let prometheus = proxy_hook(&state);
    let mut expected = HookOverrides::default();
    expected.post_call.success = true;
    expected.post_call.failure = true;
    assert_eq!(prometheus.overrides(), expected);
    assert_eq!(prometheus.class_name(), "PrometheusLogger");
    assert!(!prometheus.is_base_logger());
    assert!(!prometheus.enforces_request_content());
    assert!(!prometheus.use_native_lifecycle_hooks());
    assert!(prometheus.guardrail().is_none());
}

#[rstest]
#[case::http(
    ProxyHookError::Http { status: 401, detail: "bad key".to_owned() },
    "HTTPException",
    "401"
)]
#[case::proxy(
    ProxyHookError::Proxy(Box::new(ProxyException {
        message: "upstream failed".to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: "500".to_owned(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    })),
    "ProxyException",
    "500"
)]
#[case::guardrail(
    ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: true,
    },
    "GuardrailRaisedException",
    "400"
)]
#[case::sensitive_data_route(
    ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
        session_id: "session-1".to_owned(),
        route_to_model: "private-model".to_owned(),
        guardrail_name: None,
        sticky_session_routing: false,
        detection_info: BTreeMap::new(),
    })),
    "SensitiveDataRouteException",
    "None"
)]
#[case::modify_response(
    ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
        message: "rewritten".to_owned(),
        model: "gpt-4".to_owned(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    })),
    "ModifyResponseException",
    "None"
)]
#[case::rejected(
    ProxyHookError::RejectedRequest { message: "refused".to_owned(), model: "gpt-4".to_owned() },
    "RejectedRequestError",
    "400"
)]
#[case::provider(
    ProxyHookError::Provider { status: 429, message: "rate limited".to_owned() },
    "Exception",
    "429"
)]
#[case::other(ProxyHookError::Other("boom".to_owned()), "Exception", "None")]
#[tokio::test]
async fn a_failure_counts_under_its_class_and_keeps_the_client_error(
    #[case] error: ProxyHookError,
    #[case] class: &str,
    #[case] status: &str,
) {
    let state = state_for(&config(PROMETHEUS_CALLBACKS));
    let prometheus = proxy_hook(&state);
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = JsonMap::new();
    let reply = prometheus
        .post_call_failure(&mut data, &error, &caller, None)
        .await
        .unwrap();
    assert_eq!(reply, FailureReply::Original);
    assert_eq!(failed_label(&state, "exception_class"), class);
    assert_eq!(failed_label(&state, "exception_status"), status);
}

// LiteLLM keeps a refused key off the 401 sample, and every other status labels the key the caller carries
#[rstest]
#[case::unauthorized(401, "None")]
#[case::bad_request(400, "plain-key")]
#[tokio::test]
async fn only_a_401_leaves_the_key_off_the_failed_sample(
    #[case] status: u16,
    #[case] hashed: &str,
) {
    let state = state_for(&config(PROMETHEUS_CALLBACKS));
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "api_key".to_owned(),
        JsonData::String("plain-key".to_owned()),
    )])))
    .unwrap();
    let error = ProxyHookError::Http {
        status,
        detail: "refused".to_owned(),
    };
    proxy_hook(&state)
        .post_call_failure(&mut JsonMap::new(), &error, &caller, None)
        .await
        .unwrap();
    assert_eq!(failed_label(&state, "hashed_api_key"), hashed);
}

#[rstest]
#[case::callbacks(PROMETHEUS_CALLBACKS, &[("prometheus", "PrometheusLogger")])]
#[case::success_callback_only("litellm_settings:\n  success_callback: [prometheus]\n", &[])]
#[case::failure_callback_only("litellm_settings:\n  failure_callback: [prometheus]\n", &[])]
#[tokio::test]
async fn only_litellm_callbacks_register_the_proxy_hook(
    #[case] source: &str,
    #[case] expected: &[(&str, &str)],
) {
    let state = state_for(&config(source));
    let hooks = configured(&state.config, &mut |name, args| {
        hook_for(name, args, &state)
    })
    .unwrap();
    let registered: Vec<(&str, &str)> = hooks
        .iter()
        .map(|(name, hook)| (name.as_str(), hook.class_name()))
        .collect();
    assert_eq!(registered, expected);
}
