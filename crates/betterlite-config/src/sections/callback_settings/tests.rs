#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret;

use super::generic_api::GenericApiEntry;
use super::names::CallbackName;
use super::{RawCallbackList, Settings};
use crate::loader::{ConfigError, ConfigLoader};

const EXPECTED_NAMES: [&str; 73] = [
    "lago",
    "openmeter",
    "logfire",
    "literalai",
    "litellm_agent",
    "dynamic_rate_limiter",
    "dynamic_rate_limiter_v3",
    "langsmith",
    "prometheus",
    "otel",
    "datadog",
    "datadog_metrics",
    "datadog_llm_observability",
    "galileo",
    "braintrust",
    "arize",
    "arize_phoenix",
    "langtrace",
    "gcs_bucket",
    "azure_storage",
    "opik",
    "argilla",
    "mlflow",
    "langfuse",
    "langfuse_otel",
    "weave_otel",
    "pagerduty",
    "humanloop",
    "azure_sentinel",
    "gcs_pubsub",
    "agentops",
    "anthropic_cache_control_hook",
    "generic_api",
    "resend_email",
    "sendgrid_email",
    "smtp_email",
    "deepeval",
    "s3_v2",
    "clickhouse",
    "pointfive",
    "zerobus",
    "aws_sqs",
    "vector_store_pre_call_hook",
    "dotprompt",
    "bitbucket",
    "gitlab",
    "cloudzero",
    "focus",
    "mavvrik",
    "vantage",
    "posthog",
    "levo",
    "compression_interception",
    "newrelic",
    "signoz",
    "sentry",
    "slack",
    "traceloop",
    "athina",
    "helicone",
    "lunary",
    "promptlayer",
    "dynamodb",
    "s3",
    "wandb",
    "supabase",
    "greenscale",
    "datadog_cost_management",
    "sample_callback",
    "rubrik",
    "sumologic",
    "qualifire_eval",
    "ramp",
];

enum Scenario {
    EmptyLists,
    AcceptedName(&'static str, &'static str),
    RejectedName(&'static str, &'static str),
    EveryList(&'static [&'static str]),
    NameOrder,
    NameRoundTrip,
    SettingsScalars,
    SettingsDebugRedacts,
    Capacity(&'static [(&'static str, &'static str)], usize),
    ScalarCallbacks(&'static str),
    StringCallbacks(&'static str),
    ScalarSuccessCallback(&'static str),
    ScalarEntry(&'static str),
    ResolvedSetting(&'static [(&'static str, &'static str)]),
    MissingSetting,
    NestedOwner,
    OtelUnknownScalar,
    OtelUnknownNested,
    NestedOwnerless,
    CallbackListShapes,
}

fn assert_every_name_round_trips() {
    for callback in CallbackName::ALL.iter().copied() {
        assert_eq!(CallbackName::from_name(callback.as_str()), Some(callback));
    }
}

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(config.sections.callback_settings)
}

fn variables(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::empty_lists_load(Scenario::EmptyLists)]
#[case::langsmith_in_callbacks_loads(Scenario::AcceptedName("callbacks", "langsmith"))]
#[case::pagerduty_in_callbacks_loads(Scenario::AcceptedName("callbacks", "pagerduty"))]
#[case::s3_in_success_callback_loads(Scenario::AcceptedName("success_callback", "s3"))]
#[case::rubrik_in_failure_callback_loads(Scenario::AcceptedName("failure_callback", "rubrik"))]
#[case::not_a_callback_fails_with_its_list_path(Scenario::RejectedName(
    "callbacks",
    "not_a_callback"
))]
#[case::hide_secrets_fails_with_its_list_path(Scenario::RejectedName(
    "success_callback",
    "hide_secrets"
))]
#[case::wrong_case_name_fails_with_its_list_path(Scenario::RejectedName("callbacks", "Langfuse"))]
#[case::scalar_known_callback_fails_startup(Scenario::ScalarCallbacks("pagerduty"))]
#[case::every_unknown_list_is_named(Scenario::EveryList(&[
    "litellm_settings.callbacks",
    "litellm_settings.success_callback",
    "litellm_settings.failure_callback",
]))]
#[case::all_names_are_listed_in_order(Scenario::NameOrder)]
#[case::every_name_round_trips(Scenario::NameRoundTrip)]
#[case::callback_settings_scalars_keep_their_text(Scenario::SettingsScalars)]
#[case::callback_settings_debug_redacts_credentials(Scenario::SettingsDebugRedacts)]
#[case::capacity_defaults_to_one_hundred(Scenario::Capacity(&[], 100))]
#[case::capacity_reads_the_environment(Scenario::Capacity(&[("LITELLM_MAX_CALLBACKS", "7")], 7))]
#[case::empty_capacity_environment_takes_the_default(Scenario::Capacity(&[("LITELLM_MAX_CALLBACKS", "")], 100))]
#[case::invalid_capacity_environment_takes_the_default(Scenario::Capacity(&[("LITELLM_MAX_CALLBACKS", "many")], 100))]
#[case::negative_capacity_admits_nothing(Scenario::Capacity(&[("LITELLM_MAX_CALLBACKS", "-1")], 0))]
#[case::single_string_callbacks_fail_startup(Scenario::StringCallbacks(
    "litellm_settings:\n  callbacks: custom_callbacks.proxy_handler_instance\n"
))]
#[case::scalar_success_callback_fails_as_yaml(Scenario::ScalarSuccessCallback(
    "litellm_settings:\n  success_callback: langfuse\n"
))]
#[case::non_string_callback_entry_fails_as_yaml(Scenario::ScalarEntry(
    "litellm_settings:\n  callbacks: [1]\n"
))]
#[case::callback_setting_resolves_an_environment_reference(Scenario::ResolvedSetting(&[
    ("CALLBACK_SECRET", "sk-resolved"),
]))]
#[case::callback_setting_missing_environment_variable_fails(Scenario::MissingSetting)]
#[case::nested_settings_value_owned_by_another_section(Scenario::NestedOwner)]
#[case::unknown_otel_scalar_is_kept(Scenario::OtelUnknownScalar)]
#[case::unknown_otel_nested_value_is_unsupported(Scenario::OtelUnknownNested)]
#[case::nested_settings_value_without_an_owner_is_unsupported(Scenario::NestedOwnerless)]
#[case::callback_list_shapes_keep_their_names(Scenario::CallbackListShapes)]
fn callback_registry_tests_behavior(#[case] scenario: Scenario) {
    match scenario {
        Scenario::EmptyLists => {
            let settings = load(
                "litellm_settings:\n  callbacks: []\n  success_callback: []\n  failure_callback: []\n",
                &[],
            )
            .unwrap();
            assert!(settings.callbacks.is_empty());
            assert!(settings.success_callback.is_empty());
            assert!(settings.failure_callback.is_empty());
            assert!(settings.callback_settings.is_empty());
            assert_eq!(settings.max_callbacks, 100);
        }
        Scenario::AcceptedName(list, name) => {
            let source = format!("litellm_settings:\n  {list}: [\"{name}\"]\n");
            let settings = load(&source, &[]).unwrap();
            let stored = match list {
                "callbacks" => &settings.callbacks,
                "success_callback" => &settings.success_callback,
                _ => &settings.failure_callback,
            };
            assert_eq!(stored, &[name.to_owned()]);
        }
        Scenario::RejectedName(list, name) => {
            let source = format!("litellm_settings:\n  {list}: [\"{name}\"]\n");
            let error = load(&source, &[]).unwrap_err();
            let path = format!("litellm_settings.{list}");
            assert!(matches!(error, ConfigError::Unsupported { paths } if paths == [path]));
        }
        Scenario::EveryList(paths) => {
            let error = load(
                "litellm_settings:\n  callbacks: [not_a_callback]\n  success_callback: [not_a_callback]\n  failure_callback: [not_a_callback]\n",
                &[],
            )
            .unwrap_err();
            assert!(matches!(error, ConfigError::Unsupported { paths: found } if found == paths));
        }
        Scenario::NameOrder => {
            assert_eq!(CallbackName::ALL.len(), 73);
            let listed: Vec<&str> = CallbackName::ALL
                .iter()
                .map(|callback| callback.as_str())
                .collect();
            assert_eq!(listed, EXPECTED_NAMES);
        }
        Scenario::NameRoundTrip => assert_every_name_round_trips(),
        Scenario::SettingsScalars => {
            let settings = load(
                "callback_settings:\n  langfuse:\n    endpoint: https://collector\n    capture: true\n    retries: 3\n    timeout: 1.5\n    optional: null\n",
                &[],
            )
            .unwrap();
            let entry = settings
                .callback_settings
                .get("langfuse")
                .expect("langfuse settings are kept");
            assert_eq!(
                entry.exposed_variables(),
                variables(&[
                    ("endpoint", "https://collector"),
                    ("capture", "True"),
                    ("retries", "3"),
                    ("timeout", "1.5"),
                ])
            );
            let debug = format!("{settings:?}");
            assert!(debug.contains("optional"));
            assert!(debug.contains("Null"));
        }
        Scenario::SettingsDebugRedacts => {
            let settings = load(
                "callback_settings:\n  langfuse:\n    langfuse_secret: sk-secret\n    headers: api-key=secret\n",
                &[],
            )
            .unwrap();
            let debug = format!("{settings:?}");
            assert!(!debug.contains("sk-secret"));
            assert!(!debug.contains("api-key=secret"));
            let entry = settings
                .callback_settings
                .get("langfuse")
                .expect("langfuse settings are kept");
            assert_eq!(
                entry.exposed_variables(),
                variables(&[
                    ("langfuse_secret", "sk-secret"),
                    ("headers", "api-key=secret"),
                ])
            );
        }
        Scenario::Capacity(environment, expected) => {
            let settings = load("", environment).unwrap();
            assert_eq!(settings.max_callbacks, expected);
        }
        Scenario::ScalarCallbacks(name) => {
            let source = format!("litellm_settings:\n  callbacks: {name}\n");
            let error = load(&source, &[]).unwrap_err();
            assert!(matches!(error, ConfigError::Unsupported { paths }
                if paths == ["litellm_settings.callbacks"]));
        }
        Scenario::StringCallbacks(source) => {
            let error = load(source, &[]).unwrap_err();
            assert!(matches!(error, ConfigError::Unsupported { paths }
                if paths == ["litellm_settings.callbacks"]));
        }
        Scenario::ScalarSuccessCallback(source) => {
            let error = load(source, &[]).unwrap_err();
            assert!(matches!(error, ConfigError::Yaml { .. }));
        }
        Scenario::ResolvedSetting(environment) => {
            let settings = load(
                "callback_settings:\n  langfuse:\n    langfuse_secret: os.environ/CALLBACK_SECRET\n",
                environment,
            )
            .unwrap();
            let entry = settings
                .callback_settings
                .get("langfuse")
                .expect("langfuse settings are kept");
            assert_eq!(
                entry.exposed_variables(),
                variables(&[("langfuse_secret", "sk-resolved")])
            );
        }
        Scenario::MissingSetting => {
            let error = load(
                "callback_settings:\n  langfuse:\n    langfuse_secret: os.environ/CALLBACK_SECRET\n",
                &[],
            )
            .unwrap_err();
            assert!(
                matches!(error, ConfigError::MissingEnvironment { variable, path }
                if variable == "CALLBACK_SECRET" && path == "callback_settings.langfuse.langfuse_secret")
            );
        }
        Scenario::ScalarEntry(source) => {
            let error = load(source, &[]).unwrap_err();
            assert!(matches!(error, ConfigError::Yaml { .. }));
        }
        Scenario::NestedOwner => {
            let settings = load(
                "callback_settings:\n  otel:\n    endpoint: https://collector\n    optional: null\n    exporters:\n      - kind: console\n",
                &[],
            )
            .unwrap();
            let otel = settings
                .callback_settings
                .get("otel")
                .expect("otel scalars are kept");
            assert_eq!(
                otel.exposed_variables(),
                variables(&[("endpoint", "https://collector")])
            );
        }
        Scenario::OtelUnknownScalar => {
            let settings = load(
                "callback_settings:\n  otel:\n    unknown_scalar: keep-me\n",
                &[],
            )
            .unwrap();
            let otel = settings
                .callback_settings
                .get("otel")
                .expect("otel scalars are kept");
            assert_eq!(
                otel.exposed_variables(),
                variables(&[("unknown_scalar", "keep-me")])
            );
        }
        Scenario::OtelUnknownNested => {
            let error = load(
                "callback_settings:\n  otel:\n    mystery:\n      depth: 1\n",
                &[],
            )
            .unwrap_err();
            assert!(matches!(error, ConfigError::Unsupported { paths }
                if paths == ["callback_settings.otel.mystery"]));
        }
        Scenario::NestedOwnerless => {
            let error = load(
                "callback_settings:\n  custom:\n    event_types: [a]\n  generic_api:\n    endpoint: https://hook\n    headers:\n      authorization: Bearer secret\n",
                &[],
            )
            .unwrap_err();
            assert!(
                matches!(error, ConfigError::Unsupported { paths } if paths == [
                    "callback_settings.custom.event_types",
                    "callback_settings.generic_api.headers",
                ])
            );
        }
        Scenario::CallbackListShapes => {
            let one = RawCallbackList::One("one".to_owned());
            assert_eq!(one.names(), ["one"]);
            assert_eq!(one.into_names(), ["one"]);
            let many = RawCallbackList::Many(vec!["a".to_owned(), "b".to_owned()]);
            assert_eq!(many.names(), ["a", "b"]);
            assert_eq!(many.into_names(), ["a", "b"]);
        }
    }
}

const WEBHOOK: &str = "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook\n    headers:\n      Authorization: Bearer sk-hook\n";

fn webhook(lines: &str, environment: &[(&str, &str)]) -> Result<GenericApiEntry, ConfigError> {
    let source =
        format!("callback_settings:\n  my_webhook:\n    callback_type: generic_api\n{lines}");
    let settings = load(&source, environment)?;
    Ok(settings
        .generic_api_entries()
        .remove("my_webhook")
        .expect("a generic_api entry keeps its values"))
}

#[rstest]
#[case::callbacks("callbacks")]
#[case::success_callback("success_callback")]
#[case::failure_callback("failure_callback")]
fn generic_api_entry_name_loads_in_every_list(#[case] list: &str) {
    let source = format!("{WEBHOOK}litellm_settings:\n  {list}: [my_webhook]\n");
    let settings = load(&source, &[]).unwrap();
    let stored = match list {
        "callbacks" => &settings.callbacks,
        "success_callback" => &settings.success_callback,
        _ => &settings.failure_callback,
    };
    assert_eq!(stored, &["my_webhook".to_owned()]);
}

#[rstest]
#[case::no_entry("")]
#[case::other_callback_type(
    "callback_settings:\n  my_webhook:\n    callback_type: custom\n    endpoint: https://hook\n"
)]
#[case::entry_without_callback_type(
    "callback_settings:\n  my_webhook:\n    endpoint: https://hook\n"
)]
fn free_name_without_a_generic_api_entry_fails(#[case] entries: &str) {
    let source = format!("{entries}litellm_settings:\n  callbacks: [my_webhook]\n");
    let error = load(&source, &[]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.callbacks"]));
}

#[test]
fn generic_api_entry_reads_its_seven_values() {
    let lines = "    endpoint: os.environ/HOOK_URL\n    headers:\n      Authorization: os.environ/HOOK_TOKEN\n      X-Team: blue\n    event_types: [llm_api_success]\n    log_format: ndjson\n    max_retries: 3\n    retry_delay: 1.5\n    timeout: 2.5\n";
    let environment = [
        ("HOOK_URL", "https://hook/url"),
        ("HOOK_TOKEN", "Bearer sk-env"),
    ];
    let generic = webhook(lines, &environment).unwrap();
    assert_eq!(
        generic.endpoint.as_ref().map(ExposeSecret::expose_secret),
        Some("https://hook/url")
    );
    let headers: Vec<(&str, &str)> = generic
        .headers
        .as_ref()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.as_str(), value.expose_secret()))
        .collect();
    assert_eq!(
        headers,
        [("Authorization", "Bearer sk-env"), ("X-Team", "blue")]
    );
    assert_eq!(
        generic.event_types,
        Some(vec!["llm_api_success".to_owned()])
    );
    assert_eq!(generic.log_format.as_deref(), Some("ndjson"));
    assert_eq!(generic.max_retries, 3);
    assert_eq!(generic.retry_delay.to_bits(), 1.5_f64.to_bits());
    assert_eq!(generic.timeout, Some(Duration::from_millis(2500)));
    let debug = format!("{generic:?}");
    assert!(!debug.contains("sk-env"));
    assert!(!debug.contains("https://hook/url"));
}

#[test]
fn generic_api_entry_defaults_absent_values() {
    let generic = webhook("    log_format: null\n    max_retries: null\n", &[]).unwrap();
    assert!(generic.endpoint.is_none());
    assert!(generic.headers.is_none());
    assert!(generic.event_types.is_none());
    assert!(generic.log_format.is_none());
    assert_eq!(generic.max_retries, 0);
    assert_eq!(generic.retry_delay.to_bits(), 0.0_f64.to_bits());
    assert_eq!(generic.timeout, None);
}

#[rstest]
#[case::negative_retries_become_zero("max_retries: -2", &[], 0, 0.0_f64)]
#[case::one_retry_is_kept("max_retries: 1", &[], 1, 0.0_f64)]
#[case::negative_delay_becomes_zero("retry_delay: -1.5", &[], 0, 0.0_f64)]
#[case::small_delay_is_kept("retry_delay: 0.25", &[], 0, 0.25_f64)]
#[case::retries_from_the_environment(
    "max_retries: os.environ/HOOK_RETRIES",
    &[("HOOK_RETRIES", " 4 ")],
    4,
    0.0_f64
)]
#[case::empty_environment_counts_as_unset(
    "max_retries: os.environ/HOOK_RETRIES",
    &[("HOOK_RETRIES", "")],
    0,
    0.0_f64
)]
fn generic_api_entry_clamps_retry_values(
    #[case] line: &str,
    #[case] environment: &[(&str, &str)],
    #[case] retries: i64,
    #[case] delay: f64,
) {
    let generic = webhook(&format!("    {line}\n"), environment).unwrap();
    assert_eq!(generic.max_retries, retries);
    assert_eq!(generic.retry_delay.to_bits(), delay.to_bits());
}

#[rstest]
#[case::flag_retries("max_retries: true", "max_retries")]
#[case::fractional_retries("max_retries: 2.5", "max_retries")]
#[case::text_delay("retry_delay: soon", "retry_delay")]
#[case::negative_timeout("timeout: -1", "timeout")]
#[case::text_timeout("timeout: later", "timeout")]
#[case::flag_endpoint("endpoint: false", "endpoint")]
#[case::flag_log_format("log_format: true", "log_format")]
fn generic_api_entry_rejects_a_wrong_type(#[case] line: &str, #[case] key: &str) {
    let error = webhook(&format!("    {line}\n"), &[]).unwrap_err();
    let expected = format!("callback_settings.my_webhook.{key}");
    assert!(
        matches!(&error, ConfigError::InvalidScalar { path, .. }
            | ConfigError::InvalidInteger { path, .. }
            | ConfigError::InvalidFloat { path, .. } if *path == expected),
        "{error}"
    );
}

#[rstest]
#[case::other_nested_key("    extra:\n      depth: 1\n", "callback_settings.my_webhook.extra")]
#[case::headers_as_a_list("    headers: [a]\n", "callback_settings.my_webhook.headers")]
#[case::event_types_as_a_map(
    "    event_types:\n      a: b\n",
    "callback_settings.my_webhook.event_types"
)]
fn generic_api_entry_keeps_other_nested_values_unsupported(
    #[case] lines: &str,
    #[case] expected: &str,
) {
    let error = webhook(lines, &[]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths } if paths == [expected]));
}

#[test]
fn generic_api_header_missing_environment_variable_fails() {
    let error = webhook(
        "    headers:\n      Authorization: os.environ/HOOK_TOKEN\n",
        &[],
    )
    .unwrap_err();
    assert!(
        matches!(error, ConfigError::MissingEnvironment { variable, path }
        if variable == "HOOK_TOKEN" && path == "callback_settings.my_webhook.headers.Authorization")
    );
}

#[test]
fn entry_without_generic_api_type_has_no_generic_values() {
    let settings = load(
        "callback_settings:\n  langfuse:\n    endpoint: https://collector\n",
        &[],
    )
    .unwrap();
    assert!(settings.callback_settings.contains_key("langfuse"));
    assert!(settings.generic_api_entries().is_empty());
}

const ENV_TYPED_WEBHOOK: &str = "callback_settings:\n  my_webhook:\n    callback_type: os.environ/GENERIC_CB_TYPE\n    endpoint: https://hook\n    headers:\n      Authorization: Bearer sk-hook\nlitellm_settings:\n  callbacks: [my_webhook]\n";

#[test]
fn callback_type_from_the_environment_makes_a_generic_api_entry() {
    let settings = load(ENV_TYPED_WEBHOOK, &[("GENERIC_CB_TYPE", "generic_api")]).unwrap();
    assert_eq!(settings.callbacks, ["my_webhook"]);
    assert!(settings.generic_api_entries().contains_key("my_webhook"));
}

#[test]
fn callback_type_from_the_environment_naming_another_type_stays_plain() {
    let error = load(ENV_TYPED_WEBHOOK, &[("GENERIC_CB_TYPE", "custom")]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.callbacks", "callback_settings.my_webhook.headers"]));
}

#[test]
fn callback_type_from_a_missing_variable_names_its_path() {
    let error = load(ENV_TYPED_WEBHOOK, &[]).unwrap_err();
    assert!(
        matches!(error, ConfigError::MissingEnvironment { variable, path }
        if variable == "GENERIC_CB_TYPE" && path == "callback_settings.my_webhook.callback_type")
    );
}

#[test]
fn interception_list_keeps_order() {
    let settings = load(
        "litellm_settings:\n  callbacks: [websearch_interception, prometheus, code_interpreter_interception, compression_interception, websearch_interception]\n",
        &[],
    )
    .unwrap();
    assert_eq!(
        settings.callbacks,
        [
            "websearch_interception",
            "prometheus",
            "code_interpreter_interception",
            "compression_interception",
            "websearch_interception",
        ]
    );
}

#[rstest]
#[case::search("websearch_interception")]
#[case::interpreter("code_interpreter_interception")]
fn interception_is_list_only(#[case] name: &str) {
    assert!(CallbackName::from_name(name).is_none());
    let source = format!(
        "litellm_settings:\n  callbacks: [{name}]\n  success_callback: [{name}]\n  failure_callback: [{name}]\n"
    );
    let error = load(&source, &[]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.success_callback", "litellm_settings.failure_callback"]));
    let scalar = format!("litellm_settings:\n  callbacks: {name}\n");
    let error_scalar = load(&scalar, &[]).unwrap_err();
    assert!(matches!(error_scalar, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.callbacks"]));
}

#[test]
fn interception_rejects_unknown() {
    let error = load(
        "litellm_settings:\n  callbacks: [websearch_interception, unknown_interception]\n",
        &[],
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.callbacks"]));
}

#[rstest]
#[case::detect("detect_prompt_injection")]
#[case::azure("azure_content_safety")]
#[case::lakera("lakera_prompt_injection")]
#[case::aporia("aporia_prompt_injection")]
#[case::presidio("presidio")]
fn hook_name_loads_in_callbacks_only(#[case] name: &str) {
    assert!(CallbackName::from_name(name).is_none());
    // azure_content_safety stops startup without its params, and the other names never read them
    let source = format!(
        "litellm_settings:\n  callbacks: [{name}, prometheus, {name}]\n  azure_content_safety_params: {{endpoint: 'https://safety.example.com', api_key: oracle-azure-key}}\n"
    );
    let settings = load(&source, &[]).unwrap();
    assert_eq!(settings.callbacks, [name, "prometheus", name]);
    let lists =
        format!("litellm_settings:\n  success_callback: [{name}]\n  failure_callback: [{name}]\n");
    let error = load(&lists, &[]).unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.success_callback", "litellm_settings.failure_callback"]));
}

#[test]
fn hook_batch_redis_requests_loads_in_callbacks_and_fails_in_success_callback() {
    let settings = load(
        "litellm_settings:\n  callbacks: [batch_redis_requests]\n  cache: true\n",
        &[],
    )
    .unwrap();
    assert_eq!(settings.callbacks, ["batch_redis_requests"]);
    let error = load(
        "litellm_settings:\n  success_callback: [batch_redis_requests]\n",
        &[],
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["litellm_settings.success_callback"]));
}

#[rstest]
#[case::lakera(
    "lakera_prompt_injection",
    "category_thresholds:\n      jailbreak: 0.5"
)]
#[case::presidio("presidio", "pii_entities_config:\n      CREDIT_CARD: MASK")]
#[case::list("presidio", "presidio_ad_hoc_recognizers: [a, b]")]
fn hook_entry_nested_value_loads(#[case] name: &str, #[case] nested: &str) {
    let source = format!(
        "callback_settings:\n  {name}:\n    api_key: sk-hook\n    {nested}\nlitellm_settings:\n  callbacks: [{name}]\n"
    );
    let settings = load(&source, &[]).unwrap();
    assert_eq!(settings.callbacks, [name]);
    let entry = &settings.callback_settings[name];
    assert_eq!(
        entry.exposed_variables(),
        variables(&[("api_key", "sk-hook")])
    );
}

#[test]
fn hook_entry_without_args_keeps_nested_values_unsupported() {
    let error = load(
        "callback_settings:\n  aporia_prompt_injection:\n    extra:\n      depth: 1\n",
        &[],
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Unsupported { paths }
        if paths == ["callback_settings.aporia_prompt_injection.extra"]));
}
