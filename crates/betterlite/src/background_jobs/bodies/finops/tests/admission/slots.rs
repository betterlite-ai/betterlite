use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::{Raw, Settings};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::catalog::{CatalogInputs, LoggerCatalog};
use betterlite_logging::registry::phases::CallbackList as RegistryList;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::super::super::setup::bind;
use super::super::engines::{aws_chain, plain_client};
use super::super::loggers::events;
use super::super::support::{
    NameList, TestExports, TestResolver, base_exports, environment_from, handle_without_database,
};
use super::{
    admitted_at, bound_state, failure_slots, first_sync_in, limited_state, register_logger,
};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackList, CallbackLists, CallbackState,
};

#[derive(Clone, Copy)]
enum Prior {
    Webhook,
    RegisteredWebhook,
    FullSuccess,
    YamlDirect,
    Direct,
    ResolvedDirect,
    Installed,
    Empty,
}

fn startup_catalog() -> Arc<LoggerCatalog> {
    let lookup = environment_from(&[
        ("CLICKHOUSE_URL", "http://localhost:8123"),
        ("CONFIDENT_API_KEY", "fixture"),
    ]);
    let http = plain_client();
    let inputs = CatalogInputs {
        aws: Arc::new(aws_chain(&lookup, &http)),
        env: Arc::new(lookup.clone()),
        config: Arc::new(ConfigLoader { lookup }.load("").unwrap()),
        callback_settings: BTreeMap::new(),
        tracker: TaskTracker::new(),
        shutdown: CancellationToken::new(),
        http,
    };
    Arc::new(LoggerCatalog::new(inputs))
}

fn installed_slots(exports: &TestExports, name: &str, variables: &[(&str, &str)]) -> [bool; 2] {
    let catalog = startup_catalog();
    let registry = CallbackRegistry::new(5).with_resolver(Arc::<LoggerCatalog>::clone(&catalog));
    let mut state = limited_state(5, exports, registry);
    let admitted = failure_slots(exports, &mut state, name, variables);
    assert!(catalog.existing(name).is_none());
    assert!(catalog.resolve_logger(name).unwrap().is_some());
    admitted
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
    let direct = environment_from(&[
        ("DD_API_KEY", "fixture"),
        ("DD_SITE", "datadoghq.com"),
        ("SIGNOZ_INGESTION_ENDPOINT", "https://example.test"),
    ]);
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
#[case::installed_clickhouse(Prior::Installed, "clickhouse", &[("CLICKHOUSE_URL", "http://localhost:8123"), ("CLICKHOUSE_DATABASE", "bad-name")], [true; 2])]
#[case::installed_deepeval(Prior::Installed, "deepeval", &[("CONFIDENT_API_KEY", "fixture"), ("LITELM_ENVIRONMENT", "qa")], [true; 2])]
#[case::cleared_endpoint(Prior::ResolvedDirect, "signoz", &[("SIGNOZ_INGESTION_ENDPOINT", "")], [true; 2])]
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
        Prior::Installed => {
            assert_eq!(installed_slots(&exports, name, variables), expected);
            return;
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

#[rstest]
#[case::full(
    r#"{"success_callback":["athina","dynamodb","focus"]}"#,
    r#"{"success_callback":["vantage","focus"]}"#,
    [true; 2], false
)]
#[case::async_vantage(
    r#"{"success_callback":["athina","vantage"]}"#,
    r#"{"success_callback":["focus","vantage"]}"#,
    [false, true], true
)]
#[case::sync_vantage(
    r#"{"success_callback":["dynamodb","vantage"]}"#,
    r#"{"success_callback":["focus","vantage"]}"#,
    [true, false], true
)]
fn rejected_focus_retries_in_database_order(
    #[case] initial: &str,
    #[case] changed: &str,
    #[case] expected: [bool; 2],
    #[case] focus: bool,
) {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let catalog = startup_catalog();
    let registry = CallbackRegistry::new(5).with_resolver(Arc::<LoggerCatalog>::clone(&catalog));
    let source = events(&exports, registry);
    let lists: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(Arc::clone(&lists));
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    state.vantage = Some(bind(source, &settings, &exports.environment));
    let full = serde_json::from_str(initial).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&full), env).unwrap();
    state.sync_with_environment(Some(&full), env).unwrap();
    assert!(catalog.existing("focus").is_none());
    let retry = serde_json::from_str(changed).unwrap();
    state.sync_with_environment(Some(&retry), env).unwrap();
    let destinations = [
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
    ];
    let actual = destinations.map(|list| exports.vantage_loggers.has_registered_in(list));
    assert_eq!(actual, expected);
    let registered = lists
        .entries()
        .iter()
        .any(|(_, entry)| matches!(entry, CallbackEntry::Logger(id) if id.class_name == "focus"));
    assert_eq!(registered, focus);
    assert_eq!(catalog.existing("focus").is_some(), focus);
}

#[test]
fn existing_focus_keeps_its_slots() {
    let mut registry = CallbackRegistry::new(100);
    register_logger(&mut registry, "focus", RegistryList::Success);
    let names = r#"{"success_callback":["focus","vantage"]}"#;
    assert_eq!(admitted_at(5, names, registry), [false; 2]);
}

#[test]
fn distinct_loggers_reserve_each_event() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(6, &exports, CallbackRegistry::new(100));
    let names = serde_json::from_str(r#"{"callbacks":["focus","mavvrik","vantage"]}"#).unwrap();
    state
        .sync_with_environment(Some(&names), &exports.environment)
        .unwrap();
    assert!(exports.vantage_loggers.snapshot().is_empty());
}

#[test]
fn database_focus_does_not_rebuild_yaml() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    settings.callbacks.push("focus".to_owned());
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    let mut state = bound_state(&exports, registry, &settings, &invalid);
    let names =
        serde_json::from_str(r#"{"success_callback":["focus"],"callbacks":["vantage"]}"#).unwrap();
    state
        .sync_with_environment(Some(&names), &exports.environment)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

#[test]
fn pending_focus_displaces_only_its_name() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let lists: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let failure = CallbackList::FailureCallback;
    lists.add_name(failure, "focus");
    lists.add_name(CallbackList::SuccessCallback, "focus");
    lists.add_name(failure, "athina");
    let original = lists.entries();
    let mut settings = Settings::default();
    settings.max_callbacks = 1;
    settings.failure_callback.push("focus".to_owned());
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    let mut state = CallbackState::new(Arc::clone(&lists));
    state.vantage = Some(bind(source, &settings, &invalid));
    let names = serde_json::from_str(r#"{"failure_callback":["focus"]}"#).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&names), env).unwrap();
    let removed = (failure, CallbackEntry::Name("focus".to_owned()));
    assert!(!lists.entries().contains(&removed));
    state.sync_with_environment(Some(&names), env).unwrap();
    let kept = lists.entries();
    assert_eq!(kept.len(), 2);
    assert!(!kept.contains(&removed));
    state.sync_with_environment(None, env).unwrap();
    let restored = lists.entries();
    assert!(original.iter().all(|entry| restored.contains(entry)));
}
