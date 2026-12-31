use std::sync::Arc;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::{Raw, Settings};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList as RegistryList;
use rstest::rstest;

use super::super::support::{
    NameList, TestExports, TestResolver, base_exports, environment_from, handle_without_database,
};
use super::{
    admitted_at, bound_state, failure_slots, first_sync_in, limited_state, register_logger,
};
use crate::deployment_sync::callbacks::CallbackState;

#[derive(Clone, Copy)]
enum Prior {
    Webhook,
    RegisteredWebhook,
    FullSuccess,
    YamlDirect,
    Direct,
    ResolvedDirect,
    Empty,
}

fn webhook_slots(name: &str, registry: CallbackRegistry) -> [bool; 2] {
    let yaml = format!(
        "callback_settings:
  {name}: {{callback_type: generic_api, endpoint: https://example.test, headers: {{}}}}
litellm_settings:
  success_callback: [{name}]"
    );
    let (raw, _) = Raw::parse(&yaml).unwrap();
    let mut settings = raw.convert(&environment_from(&[])).unwrap();
    settings.max_callbacks = 5;
    let names = r#"{"success_callback":["vantage"]}"#;
    first_sync_in(&settings, [&[], &[]], names, registry)
}

fn observability_state(prior: Prior, name: &str, exports: &TestExports) -> CallbackState {
    let registry = CallbackRegistry::new(100);
    let direct = environment_from(&[("DD_API_KEY", "fixture"), ("DD_SITE", "datadoghq.com")]);
    if matches!(prior, Prior::YamlDirect) {
        let mut settings = Settings::default();
        settings.max_callbacks = 5;
        settings.success_callback.push(name.to_owned());
        return bound_state(exports, registry, &settings, &direct);
    }
    let catalog = if matches!(prior, Prior::ResolvedDirect) {
        registry.with_resolver(Arc::new(TestResolver))
    } else {
        registry
    };
    let mut state = limited_state(5, exports, catalog);
    let first = format!(r#"{{"success_callback":["{name}","vantage"]}}"#);
    let config = serde_json::from_str(&first).unwrap();
    state.sync_with_environment(Some(&config), &direct).unwrap();
    assert!(exports.vantage_loggers.snapshot().is_empty());
    state
}

#[rstest]
#[case::dynamodb(Prior::Webhook, "dynamodb", &[], [true, false])]
#[case::openmeter(Prior::Webhook, "openmeter", &[], [true, false])]
#[case::registered(Prior::RegisteredWebhook, "openmeter", &[], [true, false])]
#[case::mavvrik(Prior::FullSuccess, "mavvrik", &[("MAVVRIK_FOCUS_FREQUENCY", "weekly")], [false; 2])]
#[case::yaml_direct(Prior::YamlDirect, "datadog_llm_observability", &[], [true; 2])]
#[case::fresh(Prior::Direct, "datadog_llm_observability", &[], [true; 2])]
#[case::resolved(Prior::ResolvedDirect, "datadog_llm_observability", &[], [true; 2])]
#[case::ttl(Prior::Empty, "langfuse", &[("LANGFUSE_PUBLIC_KEY", "public"), ("LANGFUSE_SECRET_KEY", "fixture"), ("LANGFUSE_PROMPT_CACHE_DEFAULT_TTL_SECONDS", "soon")], [true; 2])]
#[case::database(Prior::Empty, "clickhouse", &[("CLICKHOUSE_URL", "http://localhost:8123"), ("CLICKHOUSE_DATABASE", "bad-name")], [true; 2])]
#[case::environment(Prior::Empty, "deepeval", &[("CONFIDENT_API_KEY", "fixture"), ("LITELM_ENVIRONMENT", "qa")], [true; 2])]
fn vantage_capacity(
    #[case] prior: Prior,
    #[case] name: &'static str,
    #[case] variables: &[(&str, &str)],
    #[case] expected: [bool; 2],
) {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut registry = CallbackRegistry::new(100);
    let mut state = match prior {
        Prior::Webhook | Prior::RegisteredWebhook => {
            if matches!(prior, Prior::RegisteredWebhook) {
                register_logger(&mut registry, name, RegistryList::Success);
            }
            assert_eq!(webhook_slots(name, registry), expected);
            return;
        }
        Prior::FullSuccess => {
            let mut settings = Settings::default();
            settings.max_callbacks = 5;
            settings
                .success_callback
                .extend([name.to_owned(), "dynamodb".to_owned()]);
            bound_state(&exports, registry, &settings, &exports.environment)
        }
        Prior::YamlDirect | Prior::Direct | Prior::ResolvedDirect => {
            observability_state(prior, name, &exports)
        }
        Prior::Empty => limited_state(5, &exports, registry),
    };
    assert_eq!(
        failure_slots(&exports, &mut state, name, variables),
        expected
    );
}

#[rstest]
#[case::missing(r#"{"success_callback":["pointfive","vantage"]}"#, true)]
#[case::configured(
    r#"{"success_callback":["pointfive","vantage"],"pointfive_params":{"api_key":"fixture"}}"#,
    false
)]
fn pointfive_needs_a_key(#[case] names: &str, #[case] room: bool) {
    let resolved = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    assert_eq!(admitted_at(5, names, CallbackRegistry::new(100)), [room; 2]);
    assert_eq!(admitted_at(5, names, resolved), [room; 2]);
}

#[test]
fn focus_uses_deployment_offset() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let mut state = limited_state(5, &exports, registry);
    // Cache Vantage before the invalid offset would also prevent its construction.
    let first = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state
        .sync_with_environment(Some(&first), &exports.environment)
        .unwrap();
    assert!(!exports.vantage_loggers.snapshot().is_empty());
    let invalid = [("FOCUS_CRON_OFFSET", "soon")];
    assert_eq!(
        failure_slots(&exports, &mut state, "focus", &invalid),
        [true; 2]
    );
}
