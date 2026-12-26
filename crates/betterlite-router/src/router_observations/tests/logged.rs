use std::time::Duration;

use betterlite_logging::logging_state::LoggingInit;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_observations::logged::{
    async_failure_event, counted_tokens, deployment_usage, logged_total_tokens, model_info_id,
    request_facts,
};
use crate::router_observations::success::RequestFacts;
use crate::router_observations::usage::DeploymentUsage;

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

// a logging object for an async chat call, started at 2026-01-01T00:00:00Z, with the given litellm_params
pub(crate) fn logging_state(litellm_params: JsonObject) -> LoggingState {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap(),
        litellm_call_id: "call-1".to_owned(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params,
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

fn spec(extra: &str, litellm_params: &str, model_info: &str) -> DeploymentSpec {
    DeploymentSpec {
        model_name: "gpt".to_owned(),
        litellm_params: object(litellm_params),
        model_info: object(model_info),
        extra: object(extra),
    }
}

#[test]
fn request_facts_read_the_stamped_metadata_and_model_info() {
    let params = object(
        r#"{"metadata": {"model_group": "gpt", "deployment": "openai/gpt-4o"}, "model_info": {"id": "dep-1"}}"#,
    );
    assert_eq!(
        request_facts(&params),
        RequestFacts {
            model_group: Some("gpt"),
            deployment_name: "openai/gpt-4o",
            deployment_id: Some("dep-1"),
        }
    );
}

// the deployment name formats as None when metadata has no text for it, and only a text id names the deployment
#[rstest]
#[case::no_metadata(r#"{"model_info": {"id": "dep-1"}}"#, None, "None", Some("dep-1"))]
#[case::metadata_not_a_mapping(r#"{"metadata": "gpt"}"#, None, "None", None)]
#[case::deployment_not_text(
    r#"{"metadata": {"model_group": "gpt", "deployment": 7}}"#,
    Some("gpt"),
    "None",
    None
)]
#[case::model_info_not_a_mapping(r#"{"model_info": "dep-1"}"#, None, "None", None)]
#[case::model_info_without_id(r#"{"model_info": {"mode": "chat"}}"#, None, "None", None)]
#[case::caller_metadata_id_is_ignored(
    r#"{"metadata": {"model_info": {"id": "forged"}}}"#,
    None,
    "None",
    None
)]
fn request_facts_without_a_stamp(
    #[case] params: &str,
    #[case] model_group: Option<&str>,
    #[case] deployment_name: &str,
    #[case] deployment_id: Option<&str>,
) {
    let fields = object(params);
    assert_eq!(
        request_facts(&fields),
        RequestFacts {
            model_group,
            deployment_name,
            deployment_id,
        }
    );
    assert_eq!(model_info_id(&fields), deployment_id);
}

// get_counted_usage_tokens: litellm_metadata is read first, and the first bucket with the key decides
#[rstest]
#[case::litellm_metadata_first(
    r#"{"litellm_metadata": {"_litellm_router_usage_counted_tokens": 5}, "metadata": {"_litellm_router_usage_counted_tokens": 9}}"#,
    Some(5)
)]
#[case::metadata_alone(
    r#"{"metadata": {"_litellm_router_usage_counted_tokens": 9}}"#,
    Some(9)
)]
#[case::mistyped_first_bucket_decides(
    r#"{"litellm_metadata": {"_litellm_router_usage_counted_tokens": "5"}, "metadata": {"_litellm_router_usage_counted_tokens": 9}}"#,
    None
)]
#[case::no_marker(r#"{"metadata": {"model_group": "gpt"}}"#, None)]
fn counted_tokens_follow_the_marker(#[case] params: &str, #[case] expected: Option<i64>) {
    assert_eq!(counted_tokens(&object(params)), expected);
}

#[rstest]
#[case::no_payload(r#"{"call_type": "acompletion"}"#, None)]
#[case::payload_total(r#"{"standard_logging_object": {"total_tokens": 12}}"#, Some(12))]
#[case::payload_without_total(r#"{"standard_logging_object": {"model": "gpt"}}"#, Some(0))]
#[case::payload_not_a_mapping(r#"{"standard_logging_object": null}"#, None)]
fn logged_total_tokens_read_the_standard_payload(
    #[case] details: &str,
    #[case] expected: Option<i64>,
) {
    assert_eq!(logged_total_tokens(&object(details)), expected);
}

#[test]
fn async_failure_event_reads_the_call_details() {
    let state = logging_state(object(
        r#"{"metadata": {"model_group": "gpt", "deployment": "openai/gpt-4o"}, "model_info": {"id": "dep-1"}}"#,
    ));
    let event = async_failure_event(&state);
    assert_eq!(
        (
            event.call_type,
            event.model_group,
            event.deployment_name,
            event.deployment_id
        ),
        (
            Some("acompletion"),
            Some("gpt"),
            "openai/gpt-4o",
            Some("dep-1")
        )
    );
}

#[test]
fn async_failure_event_without_litellm_params_names_nothing() {
    let mut state = logging_state(JsonObject::new());
    state.model_call_details.shift_remove("litellm_params");
    let event = async_failure_event(&state);
    assert_eq!(
        (
            event.model_group,
            event.deployment_name,
            event.deployment_id
        ),
        (None, "None", None)
    );
}

#[rstest]
#[case::each_source_keeps_its_own_limit(
    r#"{"tpm": 1000, "rpm": 10}"#,
    r#"{"model": "openai/gpt-4o", "tpm": 2000, "rpm": 20}"#,
    r#"{"id": "dep-1", "tpm": 3000, "rpm": 30}"#,
    DeploymentUsage {
        tpm: Some(1000),
        rpm: Some(10),
        params_tpm: Some(2000),
        params_rpm: Some(20),
        model_info_tpm: Some(3000),
        model_info_rpm: Some(30),
        io_token_limits: false,
    }
)]
#[case::io_limits_alone(
    "{}",
    r#"{"model": "openai/gpt-4o", "itpm": 500}"#,
    r#"{"id": "dep-1"}"#,
    DeploymentUsage {
        tpm: None,
        rpm: None,
        params_tpm: None,
        params_rpm: None,
        model_info_tpm: None,
        model_info_rpm: None,
        io_token_limits: true,
    }
)]
#[case::nothing_configured(
    "{}",
    r#"{"model": "openai/gpt-4o"}"#,
    r#"{"id": "dep-1"}"#,
    DeploymentUsage::default()
)]
fn deployment_usage_reads_the_configured_limits(
    #[case] extra: &str,
    #[case] litellm_params: &str,
    #[case] router_info: &str,
    #[case] expected: DeploymentUsage,
) {
    let deployment = spec(extra, litellm_params, r#"{"id": "dep-1"}"#);
    assert_eq!(
        deployment_usage(&deployment, &object(router_info)),
        expected
    );
}
