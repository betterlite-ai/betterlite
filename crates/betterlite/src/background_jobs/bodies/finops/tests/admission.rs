mod slots;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::callback_settings::{Raw, Settings};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList as RegistryList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_server_spend::finops::vantage::store::VantageCallbackList;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::setup::admission::{Pending, pointfive_key};
use super::super::setup::bind;
use super::loggers::events;
use super::support::{
    NameList, TestExports, TestLogger, TestResolver, base_exports, environment_from,
    handle_without_database,
};
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackList, CallbackLists, CallbackState,
};
use crate::lifespan::ports::Env;

fn limited_state(limit: usize, exports: &TestExports, registry: CallbackRegistry) -> CallbackState {
    let mut settings = Settings::default();
    settings.max_callbacks = limit;
    bound_state(exports, registry, &settings, &exports.environment)
}

fn bound_state(
    exports: &TestExports,
    registry: CallbackRegistry,
    settings: &Settings,
    environment: &Env,
) -> CallbackState {
    let source = events(exports, registry);
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    state.vantage = Some(bind(source, settings, environment));
    state
}

fn admitted_at(limit: usize, names: &str, registry: CallbackRegistry) -> [bool; 2] {
    admitted_with(limit, names, registry, &[])
}

fn admitted_with(
    limit: usize,
    names: &str,
    registry: CallbackRegistry,
    env: &[(&str, &str)],
) -> [bool; 2] {
    let mut settings = Settings::default();
    settings.max_callbacks = limit;
    first_sync_in(&settings, [&[], env], names, registry)
}

// LiteLLM keeps athina as a synchronous string and dynamodb as an asynchronous one, while a compatible logger takes both
#[test]
fn plain_success_names_hold_one_slot() {
    // At a limit of five the router, the budget limiter, the cost logger and the shadow eval logger take four slots of each list.
    let resolved = || CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let athina = r#"{"success_callback":["athina","vantage"]}"#;
    assert_eq!(admitted_at(5, athina, resolved()), [false, true]);
    assert_eq!(
        admitted_at(5, athina, CallbackRegistry::new(100)),
        [false, true]
    );
    let dynamodb = r#"{"success_callback":["dynamodb","vantage"]}"#;
    assert_eq!(admitted_at(5, dynamodb, resolved()), [true, false]);
    assert_eq!(
        admitted_at(5, dynamodb, CallbackRegistry::new(100)),
        [true, false]
    );
    // A general name outside the compatible set stays in litellm.callbacks and takes no event slot.
    let general = r#"{"callbacks":["athina","vantage"]}"#;
    assert_eq!(admitted_at(5, general, resolved()), [true, true]);
}

#[test]
fn compatible_names_use_both_lists() {
    let resolved = || CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let langfuse = r#"{"success_callback":["langfuse","vantage"]}"#;
    assert_eq!(admitted_at(5, langfuse, resolved()), [false, false]);
    // Before the resolver is installed a logger takes its slots only when LiteLLM would initialize it.
    assert_eq!(
        admitted_at(5, langfuse, CallbackRegistry::new(100)),
        [true, true]
    );
    let focus = r#"{"success_callback":["focus","vantage"]}"#;
    assert_eq!(
        admitted_at(5, focus, CallbackRegistry::new(100)),
        [false, false]
    );
    let mavvrik = r#"{"success_callback":["mavvrik","vantage"]}"#;
    assert_eq!(
        admitted_at(5, mavvrik, CallbackRegistry::new(100)),
        [false, false]
    );
    // An earlier plain name in the event lists does not count as the pending logger being built.
    let behind = r#"{"success_callback":["athina","focus","vantage"]}"#;
    assert_eq!(
        admitted_at(5, behind, CallbackRegistry::new(100)),
        [false, false]
    );
    let alone = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(5, alone, resolved()), [true, true]);
    assert_eq!(admitted_at(4, alone, resolved()), [false, false]);
}

// Trying the database logger removes the stranded YAML name from its synchronous list alone, and the undo restores it
#[test]
fn stranded_yaml_name_leaves_its_list() {
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    settings.max_callbacks = 5;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let registry = Arc::clone(&source.registry);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(registry));
    lists.add_name(CallbackList::SuccessCallback, "vantage");
    let mut state = CallbackState::new(Arc::clone(&lists));
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"success_callback":["my_handler","vantage"]}"#).unwrap();
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let entries = lists.entries();
    let handler = CallbackEntry::Name("my_handler".to_owned());
    assert!(entries.contains(&(CallbackList::SuccessCallback, handler)));
    let synchronous = entries
        .iter()
        .filter(|(list, _)| *list == CallbackList::SuccessCallback);
    assert_eq!(synchronous.count(), 2);
    assert!(entries.iter().any(|(list, entry)| {
        *list == CallbackList::AsyncSuccessCallback && entry.class() == "vantage"
    }));
    state.sync_with_environment(None, &corrected).unwrap();
    let plain = CallbackEntry::Name("vantage".to_owned());
    assert_eq!(lists.entries(), [(CallbackList::SuccessCallback, plain)]);
}

// A database logger the registry cannot build yet still takes its slots when LiteLLM would initialize it
#[test]
fn pending_loggers_follow_the_environment() {
    let defaults = environment_from(&[]);
    let keyed = Pending::kept(&defaults, true, &BTreeMap::new());
    assert!(keyed.initializes("focus"));
    assert!(keyed.initializes("anthropic_cache_control_hook"));
    assert!(keyed.initializes("vector_store_pre_call_hook"));
    assert!(keyed.initializes("litellm_agent"));
    assert!(keyed.initializes("pointfive"));
    assert!(keyed.initializes("otel"));
    assert!(keyed.initializes("cloudzero"));
    assert!(keyed.initializes("mavvrik"));
    assert!(!keyed.initializes("openmeter"));
    assert!(!keyed.initializes("langfuse"));
    let changed = environment_from(&[
        ("LITELLM_OTEL_V2", "true"),
        ("FOCUS_CRON_OFFSET", "soon"),
        ("OPENMETER_API_KEY", "fixture"),
    ]);
    let unkeyed = Pending::kept(&changed, false, &BTreeMap::new());
    assert!(unkeyed.initializes("otel"));
    assert!(unkeyed.initializes("openmeter"));
    assert!(!unkeyed.initializes("focus"));
    assert!(!unkeyed.initializes("mavvrik"));
    assert!(!unkeyed.initializes("pointfive"));
    assert!(!unkeyed.initializes("langfuse"));
    assert!(!unkeyed.initializes("logfire"));
    let blank = environment_from(&[
        ("OPENMETER_API_KEY", ""),
        ("MAVVRIK_FOCUS_FREQUENCY", ""),
        ("MAVVRIK_FOCUS_MAX_ROWS", ""),
    ]);
    let empty = Pending::kept(&blank, false, &BTreeMap::new());
    assert!(!empty.initializes("openmeter"));
    assert!(empty.initializes("mavvrik"));
}

// MavvrikFocusLogger accepts only a daily frequency in any case and an integer row limit
#[test]
fn mavvrik_settings_decide_its_slots() {
    let daily = [
        ("MAVVRIK_FOCUS_FREQUENCY", "DAILY"),
        ("MAVVRIK_FOCUS_MAX_ROWS", "10"),
    ];
    let accepted = environment_from(&daily);
    assert!(Pending::kept(&accepted, false, &BTreeMap::new()).initializes("mavvrik"));
    let weekly = environment_from(&[("MAVVRIK_FOCUS_FREQUENCY", "weekly")]);
    assert!(!Pending::kept(&weekly, false, &BTreeMap::new()).initializes("mavvrik"));
    let rows = environment_from(&[("MAVVRIK_FOCUS_MAX_ROWS", "many")]);
    assert!(!Pending::kept(&rows, false, &BTreeMap::new()).initializes("mavvrik"));
}

// Two settings naming one pending logger reserve its slots once, and a kept registration holds them across syncs until it goes
#[test]
fn pending_reservations_follow_registrations() {
    let overlap = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let keyed = environment_from(&[("POINTFIVE_API_KEY", "fixture")]);
    let shared_loggers = &overlap.vantage_loggers;
    let mut shared = limited_state(6, &overlap, CallbackRegistry::new(100));
    let overlapping = serde_json::from_str(
        r#"{"success_callback":["pointfive"],"callbacks":["pointfive","vantage"]}"#,
    )
    .unwrap();
    shared
        .sync_with_environment(Some(&overlapping), &keyed)
        .unwrap();
    assert!(shared_loggers.has_registered_in(VantageCallbackList::Success));
    assert!(shared_loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let loggers = &exports.vantage_loggers;
    let mut state = limited_state(5, &exports, CallbackRegistry::new(100));
    let first = serde_json::from_str(r#"{"success_callback":["pointfive","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&first), &keyed).unwrap();
    assert!(loggers.snapshot().is_empty());
    let reordered =
        serde_json::from_str(r#"{"success_callback":["vantage","pointfive"]}"#).unwrap();
    state
        .sync_with_environment(Some(&reordered), &keyed)
        .unwrap();
    assert!(loggers.snapshot().is_empty());
    let alone = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&alone), &keyed).unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// A logger keeps only the lists that had room for it, even when the registry exposes both.
#[rstest]
#[case::pending(CallbackRegistry::new(100))]
#[case::resolved(CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver)))]
fn pending_slots_follow_list_room(#[case] registry: CallbackRegistry) {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(5, &exports, registry);
    let env = &exports.environment;
    let crowded = serde_json::from_str(r#"{"success_callback":["athina","focus"]}"#).unwrap();
    state.sync_with_environment(Some(&crowded), env).unwrap();
    let ahead = serde_json::from_str(r#"{"success_callback":["vantage","focus"]}"#).unwrap();
    state.sync_with_environment(Some(&ahead), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// pointfive_params.api_key wins over POINTFIVE_API_KEY, and an empty value counts as unset
#[test]
fn pointfive_key_reads_params_then_environment() {
    let none = environment_from(&[]);
    let fallback = environment_from(&[("POINTFIVE_API_KEY", "fallback")]);
    let secret = environment_from(&[("SECRET", "key"), ("POINTFIVE_API_KEY", "")]);
    let literal: JsonValue =
        serde_json::from_str(r#"{"pointfive_params":{"api_key":"key"}}"#).unwrap();
    let empty: JsonValue = serde_json::from_str(r#"{"pointfive_params":{"api_key":""}}"#).unwrap();
    let reference: JsonValue =
        serde_json::from_str(r#"{"pointfive_params":{"api_key":"os.environ/SECRET"}}"#).unwrap();
    assert!(!pointfive_key(None, &none));
    assert!(pointfive_key(None, &fallback));
    assert!(!pointfive_key(None, &secret));
    assert!(pointfive_key(Some(&literal), &none));
    assert!(pointfive_key(Some(&empty), &fallback));
    assert!(!pointfive_key(Some(&empty), &none));
    assert!(pointfive_key(Some(&reference), &secret));
    assert!(!pointfive_key(Some(&reference), &none));
    assert!(pointfive_key(Some(&reference), &fallback));
}

// logging_callback_manager.py:151-163 refuses the YAML logger once the name, the router and the general loggers fill the list
#[test]
fn zero_limit_refuses_yaml_logger() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    let env = &exports.environment;
    let _refused = bind(events(&exports, CallbackRegistry::new(0)), &settings, env);
    settings.max_callbacks = 1;
    let _crowded = bind(events(&exports, CallbackRegistry::new(1)), &settings, env);
    assert!(exports.vantage_loggers.snapshot().is_empty());
    settings.max_callbacks = 5;
    let _asynchronous = bind(events(&exports, CallbackRegistry::new(5)), &settings, env);
    let loggers = &exports.vantage_loggers;
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    settings.max_callbacks = 6;
    let _admitted = bind(events(&exports, CallbackRegistry::new(6)), &settings, env);
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
}

fn register_logger(registry: &mut CallbackRegistry, name: &'static str, list: RegistryList) {
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(Arc::new(TestLogger(name)));
    let _registered = registry.register(identity, sink, list);
}

// Like _ProxyDBLogger, the general logger also sits in the success list, and a general Vantage logger is the one being placed
fn general_registry() -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(100);
    register_logger(&mut registry, "langfuse", RegistryList::Callbacks);
    register_logger(&mut registry, "langfuse", RegistryList::Success);
    register_logger(&mut registry, "vantage", RegistryList::Callbacks);
    registry
}

// Every general logger fans into all four event lists and counts once in each, the budget limiter before server startup registers it too
#[test]
fn general_loggers_fill_event_slots() {
    let alone = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(5, alone, general_registry()), [false, false]);
    assert_eq!(admitted_at(6, alone, general_registry()), [true, true]);
    let mut limited = general_registry();
    let limiter = "_PROXY_VirtualKeyModelMaxBudgetLimiter";
    register_logger(&mut limited, limiter, RegistryList::Callbacks);
    assert_eq!(admitted_at(6, alone, limited), [true, true]);
}

fn webhook() -> CallbackIdentity {
    let endpoint = Attribute::Text("https://webhook.test".to_owned());
    CallbackIdentity {
        class_name: "vantage".to_owned(),
        attributes: IndexMap::from([("endpoint".to_owned(), endpoint)]),
    }
}

fn webhook_registry() -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(100);
    let sink = CallbackSink::Logger(Arc::new(TestLogger("vantage")));
    let _registered = registry.register(webhook(), sink, RegistryList::Success);
    registry
}

// A YAML generic API webhook named vantage is another logger: it takes the slots it holds and stays listed beside Vantage
#[test]
fn vantage_webhook_takes_its_slots() {
    let alone = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(5, alone, webhook_registry()), [false, false]);
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = Settings::default();
    settings.max_callbacks = 6;
    let source = events(&exports, webhook_registry());
    let registry = Arc::clone(&source.registry);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(registry));
    let mut state = CallbackState::new(Arc::clone(&lists));
    state.vantage = Some(bind(source, &settings, &exports.environment));
    let config = serde_json::from_str(alone).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&config), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    let listed = (
        CallbackList::SuccessCallback,
        CallbackEntry::Logger(webhook()),
    );
    assert!(lists.entries().contains(&listed));
}

fn bound_lists(callbacks: &[&str], success: &[&str], failure: &[&str], limit: usize) -> [bool; 5] {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let mut settings = Settings::default();
    settings.max_callbacks = limit;
    settings.callbacks = owned(callbacks);
    settings.success_callback = owned(success);
    settings.failure_callback = owned(failure);
    let source = events(&exports, CallbackRegistry::new(100));
    let _registration = bind(source, &settings, &exports.environment);
    let loggers = &exports.vantage_loggers;
    [
        VantageCallbackList::Callbacks,
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
        VantageCallbackList::Failure,
        VantageCallbackList::AsyncFailure,
    ]
    .map(|list| loggers.has_registered_in(list))
}

// A YAML event logger joins a list after the general loggers only while the event names or earlier loggers leave room, and a general one fans into what the limiter, earlier loggers and event names leave
#[test]
fn yaml_lists_follow_their_room() {
    let late = bound_lists(&[], &["my_handler", "vantage"], &["vantage"], 6);
    assert_eq!(late, [false, false, true, true, true]);
    let behind = bound_lists(&["my_handler"], &["vantage"], &[], 6);
    assert_eq!(behind, [false, false, true, false, false]);
    let general = bound_lists(&["vantage"], &[], &[], 1);
    assert_eq!(general, [true, false, false, false, false]);
    assert!(!bound_lists(&["vantage"], &[], &[], 3)[2]);
    assert_eq!(bound_lists(&["vantage"], &[], &[], 4), [true; 5]);
    let crowded = bound_lists(&["my_handler", "vantage"], &["a", "b"], &[], 5);
    assert_eq!(crowded, [true, false, true, true, true]);
}

// A stranded YAML name holds its synchronous slot until the first database try removes it, and general loggers fill only the room it leaves
#[test]
fn stranded_name_holds_its_slot_once() {
    let mut settings = Settings::default();
    settings.failure_callback.push("vantage".to_owned());
    settings.max_callbacks = 1;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, general_registry());
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"failure_callback":["vantage"]}"#).unwrap();
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

// The stranded name counts once, as the held slot, even while the callback lists still show it
#[test]
fn listed_stranded_name_counts_once() {
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    settings.max_callbacks = 6;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let registry = Arc::clone(&source.registry);
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(registry));
    lists.add_name(CallbackList::SuccessCallback, "vantage");
    let mut state = CallbackState::new(Arc::clone(&lists));
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&config), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
}

// Only the registration that removed the stranded name gave its slot away, so the next one counts the restored name again
#[test]
fn yielded_slot_follows_its_registration() {
    let mut settings = Settings::default();
    settings.failure_callback.push("vantage".to_owned());
    settings.max_callbacks = 5;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let env = &exports.environment;
    let general = serde_json::from_str(r#"{"callbacks":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&general), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
    let failure = serde_json::from_str(r#"{"failure_callback":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&failure), env).unwrap();
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

// A kept database Vantage logger keeps its lists when later general loggers fill them, as LiteLLM skips a class an event lists
#[test]
fn kept_registration_keeps_its_lists() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    let source = events(&exports, CallbackRegistry::new(100));
    let registry = Arc::clone(&source.registry);
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&registry)));
    let mut state = CallbackState::new(lists);
    state.vantage = Some(bind(source, &settings, &exports.environment));
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&config), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    register_logger(
        &mut registry.write().unwrap(),
        "langfuse",
        RegistryList::Callbacks,
    );
    state.sync_with_environment(Some(&config), env).unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// A database Vantage logger decides its lists again when its setting changes, and leaves the lists that lost their room
#[test]
fn owned_events_decide_again() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(5, &exports, CallbackRegistry::new(100));
    let env = &exports.environment;
    let general = serde_json::from_str(r#"{"callbacks":["vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&general), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    let behind = serde_json::from_str(r#"{"failure_callback":["focus","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&behind), env).unwrap();
    assert!(loggers.snapshot().is_empty());
}

// The first database sync runs before the server registers anything, against the lists startup left
fn first_sync(settings: &Settings, bind_env: &[(&str, &str)], names: &str) -> [bool; 2] {
    first_sync_in(settings, [bind_env, &[]], names, CallbackRegistry::new(100))
}

// Vantage binds with the first environment and the database sync runs with the second
fn first_sync_in(
    settings: &Settings,
    [bind_env, sync_env]: [&[(&str, &str)]; 2],
    names: &str,
    registry: CallbackRegistry,
) -> [bool; 2] {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = bound_state(&exports, registry, settings, &environment_from(bind_env));
    let config = serde_json::from_str(names).unwrap();
    let environment = environment_from(sync_env);
    state
        .sync_with_environment(Some(&config), &environment)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    [
        VantageCallbackList::Success,
        VantageCallbackList::AsyncSuccess,
    ]
    .map(|list| loggers.has_registered_in(list))
}

// utils.py:1388-1417 fans a YAML general logger that builds into the event lists before the first database sync, and one that fails holds no event slot
#[test]
fn first_sync_counts_yaml_general_loggers() {
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    settings.callbacks.push("focus".to_owned());
    let success = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(first_sync(&settings, &[], success), [false, false]);
    let invalid = [("FOCUS_CRON_OFFSET", "soon")];
    assert_eq!(first_sync(&settings, &invalid, success), [true, true]);
    settings.max_callbacks = 6;
    assert_eq!(first_sync(&settings, &[], success), [true, true]);
    // Focus is already in the event lists, so the database name takes no further slot.
    let both = r#"{"success_callback":["focus","vantage"]}"#;
    assert_eq!(first_sync(&settings, &[], both), [true, true]);
}

// utils.py:601-614 drops the YAML string of a logger the database sync builds, and keeps it when the event already lists the class
#[test]
fn yaml_event_strings_follow_database_builds() {
    let mut settings = Settings::default();
    settings.max_callbacks = 6;
    settings.success_callback.push("focus".to_owned());
    let both = r#"{"success_callback":["focus","vantage"]}"#;
    let invalid = [("FOCUS_CRON_OFFSET", "soon")];
    assert_eq!(first_sync(&settings, &invalid, both), [true, true]);
    settings.callbacks.push("focus".to_owned());
    assert_eq!(first_sync(&settings, &[], both), [false, true]);
}

// A database try whose logger fails to build leaves the stranded YAML name holding its slot on the next sync
#[test]
fn failed_try_keeps_stranded_slot() {
    let mut settings = Settings::default();
    settings.success_callback.push("vantage".to_owned());
    settings.max_callbacks = 5;
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let source = events(&exports, CallbackRegistry::new(100));
    let lists = Arc::new(RegistryCallbackLists::new(Arc::clone(&source.registry)));
    let mut state = CallbackState::new(lists);
    let invalid = environment_from(&[("FOCUS_CRON_OFFSET", "soon")]);
    state.vantage = Some(bind(source, &settings, &invalid));
    let config = serde_json::from_str(r#"{"success_callback":["vantage"]}"#).unwrap();
    state
        .sync_with_environment(Some(&config), &invalid)
        .unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    let corrected = environment_from(&[("FOCUS_CRON_OFFSET", "5")]);
    state
        .sync_with_environment(Some(&config), &corrected)
        .unwrap();
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// Only the registry's general loggers fan out at startup, so a success-only logger leaves the failure lists free
#[test]
fn success_logger_leaves_failure_room() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(5, &exports, webhook_registry());
    let config = serde_json::from_str(r#"{"failure_callback":["vantage"]}"#).unwrap();
    let env = &exports.environment;
    state.sync_with_environment(Some(&config), env).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

// logging_callback_manager.py:165-212 keeps a webhook named vantage as a GenericAPILogger in the synchronous list, so the database logger counts it there and never removes it
#[test]
fn webhook_keeps_its_slot() {
    let source = "callback_settings:
  vantage:
    callback_type: generic_api
    endpoint: https://webhook.test
    headers: {X-Callback: generic}
litellm_settings:
  success_callback: [vantage]
";
    let (raw, _) = Raw::parse(source).unwrap();
    let mut settings = raw.convert(&BTreeMap::new()).unwrap();
    settings.max_callbacks = 5;
    let success = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(first_sync(&settings, &[], success), [false, true]);
    settings.max_callbacks = 6;
    assert_eq!(first_sync(&settings, &[], success), [true, true]);
}

// Repeated YAML names are one string in the list, so 99 of them leave Vantage room at the default limit
#[test]
fn repeated_yaml_names_count_once() {
    let mut names = vec!["athina"; 99];
    names.push("vantage");
    let lists = bound_lists(&[], &names, &[], 100);
    assert_eq!(lists, [false, true, true, false, false]);
}

// litellm_logging.py:4582-4588 and 5058-5074 build the agent, cache control and vector store hooks without settings, so they take their slots before the resolver
#[test]
fn credential_free_hooks_take_first_sync_slots() {
    let hook = r#"{"success_callback":["anthropic_cache_control_hook","vantage"]}"#;
    assert_eq!(
        admitted_at(5, hook, CallbackRegistry::new(100)),
        [false, false]
    );
    let logfire = r#"{"success_callback":["logfire","vantage"]}"#;
    assert_eq!(
        admitted_at(5, logfire, CallbackRegistry::new(100)),
        [true, true]
    );
}

// mavvrik_focus_logger.py:87-108 raises on a frequency other than daily, so a logger the resolver built anyway takes no slot
#[test]
fn mavvrik_settings_apply_after_resolver() {
    let resolved = || CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let mavvrik = r#"{"success_callback":["mavvrik","vantage"]}"#;
    let weekly = [("MAVVRIK_FOCUS_FREQUENCY", "weekly")];
    assert_eq!(admitted_with(5, mavvrik, resolved(), &weekly), [true, true]);
    assert_eq!(admitted_with(5, mavvrik, resolved(), &[]), [false, false]);
}

// utils.py:603-606 skips a class the event lists, so a kept pending logger keeps its lists and a list freed later goes to Vantage
#[test]
fn kept_pending_logger_keeps_its_lists() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let keyed = environment_from(&[("POINTFIVE_API_KEY", "fixture")]);
    let mut state = limited_state(5, &exports, CallbackRegistry::new(100));
    let crowded =
        serde_json::from_str(r#"{"success_callback":["athina","pointfive","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&crowded), &keyed).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    let freed = serde_json::from_str(r#"{"success_callback":["pointfive","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&freed), &keyed).unwrap();
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
}

// callback_utils.py:177-181 turns a YAML general webhook named vantage into a GenericAPILogger, and proxy/utils.py:1412-1417 fans it into every event list
#[test]
fn general_webhook_fills_event_slots() {
    let source = "callback_settings:
  vantage:
    callback_type: generic_api
    endpoint: https://webhook.test
    headers: {X-Callback: generic}
litellm_settings:
  callbacks: [vantage]
";
    let (raw, _) = Raw::parse(source).unwrap();
    let mut settings = raw.convert(&BTreeMap::new()).unwrap();
    settings.max_callbacks = 5;
    let success = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(first_sync(&settings, &[], success), [false, false]);
    settings.max_callbacks = 6;
    assert_eq!(first_sync(&settings, &[], success), [true, true]);
}

// litellm_logging.py:4590-4599 builds Prometheus with its startup settings, and LangsmithLogger raises only on a batch size int() refuses
#[test]
fn prometheus_and_langsmith_take_first_sync_slots() {
    let fresh = || CallbackRegistry::new(100);
    let prometheus = r#"{"success_callback":["prometheus","vantage"]}"#;
    assert_eq!(admitted_at(5, prometheus, fresh()), [false, false]);
    let langsmith = r#"{"success_callback":["langsmith","vantage"]}"#;
    assert_eq!(admitted_at(5, langsmith, fresh()), [false, false]);
    let sized = [("LANGSMITH_BATCH_SIZE", "64")];
    assert_eq!(admitted_with(5, langsmith, fresh(), &sized), [false, false]);
    let refused = [("LANGSMITH_BATCH_SIZE", "many")];
    assert_eq!(admitted_with(5, langsmith, fresh(), &refused), [true, true]);
}

// litellm_logging.py:4861-4864 hands back the Mavvrik logger an earlier sync built before reading its settings again
#[test]
fn built_mavvrik_survives_later_settings() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let resolved = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let mut state = limited_state(5, &exports, resolved);
    let config = serde_json::from_str(r#"{"success_callback":["mavvrik","vantage"]}"#).unwrap();
    let valid = environment_from(&[]);
    state.sync_with_environment(Some(&config), &valid).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.snapshot().is_empty());
    let weekly = environment_from(&[("MAVVRIK_FOCUS_FREQUENCY", "weekly")]);
    state.sync_with_environment(Some(&config), &weekly).unwrap();
    assert!(loggers.snapshot().is_empty());
}

// A YAML Mavvrik logger startup refused takes no slot, even after the catalog built one without its settings
#[test]
fn refused_yaml_mavvrik_leaves_slots() {
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    settings.callbacks.push("mavvrik".to_owned());
    let catalog = || {
        let mut registry = CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
        register_logger(&mut registry, "mavvrik", RegistryList::Callbacks);
        registry
    };
    let success = r#"{"success_callback":["vantage"]}"#;
    let weekly = [("MAVVRIK_FOCUS_FREQUENCY", "weekly")];
    assert_eq!(
        first_sync_in(&settings, [&weekly, &[]], success, catalog()),
        [true, true]
    );
    assert_eq!(
        first_sync_in(&settings, [&[], &[]], success, catalog()),
        [false, false]
    );
}

// utils.py:601-605 gives the v3 limiter no usage cache, so only one startup built is reused and a database-only one takes no slot
#[test]
fn database_rate_limiter_needs_startup_instance() {
    let resolved = || CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver));
    let limiter = r#"{"success_callback":["dynamic_rate_limiter_v3","vantage"]}"#;
    assert_eq!(admitted_at(5, limiter, resolved()), [true, true]);
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    settings
        .callbacks
        .push("dynamic_rate_limiter_v3".to_owned());
    assert_eq!(first_sync(&settings, &[], limiter), [false, false]);
    assert_eq!(
        first_sync_in(&settings, [&[], &[]], limiter, resolved()),
        [false, false]
    );
}

// The registration that admitted an event owns it, so removing that registration lets the next one decide the event again
#[test]
fn owner_removal_frees_kept_events() {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let keyed = environment_from(&[("POINTFIVE_API_KEY", "fixture")]);
    let mut state = limited_state(5, &exports, CallbackRegistry::new(100));
    let both = serde_json::from_str(r#"{"success_callback":["vantage"],"callbacks":["vantage"]}"#)
        .unwrap();
    state.sync_with_environment(Some(&both), &keyed).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    let general = serde_json::from_str(r#"{"callbacks":["pointfive","vantage"]}"#).unwrap();
    state.sync_with_environment(Some(&general), &keyed).unwrap();
    assert!(!loggers.has_registered_in(VantageCallbackList::Success));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

#[rstest]
#[case::dotprompt("dotprompt", &[], false)]
#[case::generic_api("generic_api", &[("GENERIC_LOGGER_ENDPOINT", "https://example.test")], false)]
#[case::no_endpoint("generic_api", &[], true)]
#[case::empty_endpoint("generic_api", &[("GENERIC_LOGGER_ENDPOINT", "")], true)]
#[case::literal("literalai", &[], false)]
#[case::bad_batch("literalai", &[("LITERAL_BATCH_SIZE", "many")], true)]
#[case::logfire("logfire", &[("LOGFIRE_TOKEN", "fixture")], false)]
#[case::posthog("posthog", &[("POSTHOG_API_KEY", "fixture")], false)]
#[case::unconfigured("posthog", &[], true)]
#[case::datadog_agent("datadog", &[("LITELLM_DD_AGENT_HOST", "localhost")], false)]
#[case::datadog_direct("datadog", &[("DD_API_KEY", "fixture")], true)]
#[case::observability("datadog_llm_observability", &[("DD_API_KEY", "fixture"), ("DD_SITE", "datadoghq.com")], false)]
#[case::phoenix("arize_phoenix", &[], false)]
#[case::metrics("datadog_metrics", &[], false)]
#[case::registry_only("bitbucket", &[], true)]
#[case::no_cache("dynamic_rate_limiter", &[], true)]
#[case::no_v3_cache("dynamic_rate_limiter_v3", &[], true)]
#[case::deepeval("deepeval", &[("CONFIDENT_API_KEY", "fixture")], false)]
#[case::langtrace("langtrace", &[("LANGTRACE_API_KEY", "fixture")], false)]
#[case::braintrust("braintrust", &[("BRAINTRUST_API_KEY", "fixture")], false)]
#[case::signoz("signoz", &[("SIGNOZ_INGESTION_ENDPOINT", "https://example.test")], false)]
#[case::storage("azure_storage", &[("AZURE_STORAGE_ACCOUNT_NAME", "test"), ("AZURE_STORAGE_FILE_SYSTEM", "logs")], false)]
#[case::sentinel("azure_sentinel", &[], true)]
#[case::levo("levo", &[], true)]
#[case::weave("weave_otel", &[("WANDB_API_KEY", "fixture"), ("WANDB_PROJECT_ID", "test")], false)]
#[case::langfuse("langfuse", &[("LANGFUSE_PUBLIC_KEY", "public"), ("LANGFUSE_SECRET_KEY", "fixture")], false)]
#[case::pubsub("gcs_pubsub", &[("GCS_PUBSUB_PROJECT_ID", "test"), ("GCS_PUBSUB_TOPIC_ID", "topic")], false)]
#[case::lago("lago", &[("LAGO_API_KEY", "fixture"), ("LAGO_API_BASE", "https://example.test"), ("LAGO_API_EVENT_CODE", "event")], false)]
#[case::clickhouse("clickhouse", &[("CLICKHOUSE_URL", "http://localhost:8123")], false)]
#[case::bad_url("clickhouse", &[("CLICKHOUSE_URL", "invalid")], true)]
#[case::bad_port("clickhouse", &[("CLICKHOUSE_URL", "http://localhost:99999")], true)]
fn first_sync_failure_capacity(
    #[case] name: &str,
    #[case] variables: &[(&str, &str)],
    #[case] room: bool,
) {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(5, &exports, CallbackRegistry::new(100));
    assert_eq!(
        failure_slots(&exports, &mut state, name, variables),
        [room; 2]
    );
}

fn failure_slots(
    exports: &TestExports,
    state: &mut CallbackState,
    name: &str,
    variables: &[(&str, &str)],
) -> [bool; 2] {
    let names = format!(r#"{{"failure_callback":["{name}","vantage"]}}"#);
    let config = serde_json::from_str(&names).unwrap();
    let environment = environment_from(variables);
    state
        .sync_with_environment(Some(&config), &environment)
        .unwrap();
    let lists = [
        VantageCallbackList::Failure,
        VantageCallbackList::AsyncFailure,
    ];
    lists.map(|list| exports.vantage_loggers.has_registered_in(list))
}

#[rstest]
#[case::pending(CallbackRegistry::new(100))]
#[case::resolved(CallbackRegistry::new(100).with_resolver(Arc::new(TestResolver)))]
fn mavvrik_moves_between_events(#[case] registry: CallbackRegistry) {
    let exports = base_exports(handle_without_database(), NameList::holding(&[]).reader());
    let mut state = limited_state(5, &exports, registry);
    let first = serde_json::from_str(r#"{"success_callback":["mavvrik"]}"#).unwrap();
    let daily = environment_from(&[("MAVVRIK_FOCUS_FREQUENCY", "daily")]);
    state.sync_with_environment(Some(&first), &daily).unwrap();
    let next = serde_json::from_str(
        r#"{"failure_callback":["mavvrik","vantage"],"success_callback":["vantage"]}"#,
    )
    .unwrap();
    let weekly = environment_from(&[("MAVVRIK_FOCUS_FREQUENCY", "weekly")]);
    state.sync_with_environment(Some(&next), &weekly).unwrap();
    let loggers = &exports.vantage_loggers;
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
    assert!(loggers.has_registered_in(VantageCallbackList::AsyncSuccess));
    assert!(!loggers.has_registered_in(VantageCallbackList::Failure));
    assert!(!loggers.has_registered_in(VantageCallbackList::AsyncFailure));
}

#[rstest]
#[case::same("", true)]
#[case::defaults("log_format: json_array, max_retries: 0", true)]
#[case::retry_count("max_retries: 2", false)]
#[case::format("log_format: ndjson", false)]
#[case::timeout("timeout: 3", false)]
#[case::fraction("timeout: 2.5", true)]
#[case::delay("retry_delay: 2", true)]
#[case::events("event_types: [llm_api_failure]", true)]
fn webhook_scalar_identity(#[case] extra: &str, #[case] room: bool) {
    let source = format!("callback_settings:
  one: {{callback_type: generic_api, endpoint: https://example.test, headers: {{}}}}
  two: {{callback_type: generic_api, endpoint: https://example.test, headers: {{X-Tag: other}}, {extra}}}
litellm_settings:
  callbacks: [one, two]
");
    let (raw, _) = Raw::parse(&source).unwrap();
    let mut settings = raw.convert(&BTreeMap::new()).unwrap();
    settings.max_callbacks = 6;
    let names = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(first_sync(&settings, &[], names), [room; 2]);
}

#[rstest]
#[case::configured("https://123.zerobus.test", "logs.daily.usage", false)]
#[case::invalid_workspace("https://name.zerobus.test", "logs.daily.usage", true)]
#[case::invalid_table("https://123.zerobus.test", "usage", true)]
fn zerobus_first_sync(#[case] endpoint: &str, #[case] table: &str, #[case] room: bool) {
    let vars = [
        ("ZEROBUS_SERVER_ENDPOINT", endpoint),
        ("ZEROBUS_TABLE_NAME", table),
        ("ZEROBUS_WORKSPACE_URL", "https://workspace.test"),
        ("ZEROBUS_CLIENT_ID", "fixture"),
        ("ZEROBUS_CLIENT_SECRET", "fixture"),
    ];
    let names = r#"{"success_callback":["zerobus","vantage"]}"#;
    let lists = admitted_with(5, names, CallbackRegistry::new(100), &vars);
    assert_eq!(lists, [room; 2]);
}

#[rstest]
#[case::default("dotprompt", &[], false)]
#[case::endpoint("generic_api", &[("GENERIC_LOGGER_ENDPOINT", "https://example.test")], false)]
#[case::missing("generic_api", &[], true)]
#[case::registered("bitbucket", &[], true)]
fn startup_constructor_rules(
    #[case] name: &'static str,
    #[case] environment: &[(&str, &str)],
    #[case] room: bool,
) {
    let mut settings = Settings::default();
    settings.max_callbacks = 5;
    settings.callbacks.push(name.to_owned());
    let database = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(first_sync(&settings, environment, database), [room; 2]);
    let mut registry = CallbackRegistry::new(100);
    register_logger(&mut registry, name, RegistryList::Callbacks);
    let with_logger = first_sync_in(&settings, [environment, &[]], database, registry);
    assert_eq!(with_logger, [false; 2]);
}

// The registry stores the alias as its identity, while the callback reports generic_api.
fn alias_registry() -> CallbackRegistry {
    let mut registry = CallbackRegistry::new(100);
    let identity = CallbackIdentity {
        class_name: "two".to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(Arc::new(TestLogger("generic_api")));
    let _registered = registry.register(identity, sink, RegistryList::Success);
    registry
}

#[test]
fn event_aliases_count_once() {
    let source = "callback_settings:
  one: {callback_type: generic_api, endpoint: https://example.test, headers: {}}
  two: {callback_type: generic_api, endpoint: https://example.test, headers: {}}
litellm_settings:
  callbacks: [one]
  success_callback: [two]
";
    let (raw, _) = Raw::parse(source).unwrap();
    let mut settings = raw.convert(&BTreeMap::new()).unwrap();
    settings.max_callbacks = 6;
    let names = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(
        first_sync_in(&settings, [&[], &[]], names, alias_registry()),
        [true; 2]
    );
}

// A configured webhook no YAML list names still takes the slot the registry holds it in
#[test]
fn unlisted_webhook_entry_counts() {
    let source = "callback_settings:
  two: {callback_type: generic_api, endpoint: https://example.test, headers: {}}
";
    let (raw, _) = Raw::parse(source).unwrap();
    let mut settings = raw.convert(&BTreeMap::new()).unwrap();
    settings.max_callbacks = 5;
    let names = r#"{"success_callback":["vantage"]}"#;
    let lists = first_sync_in(&settings, [&[], &[]], names, alias_registry());
    assert_eq!(lists, [false, true]);
}

// The merged registry exposes a built logger in both lists, unlike the async-only openmeter string.
#[test]
fn built_openmeter_counts_in_its_list() {
    let mut registry = CallbackRegistry::new(100);
    register_logger(&mut registry, "openmeter", RegistryList::Success);
    let names = r#"{"success_callback":["vantage"]}"#;
    assert_eq!(admitted_at(5, names, registry), [false; 2]);
}
