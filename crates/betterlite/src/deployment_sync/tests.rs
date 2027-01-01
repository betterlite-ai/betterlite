#![cfg(test)]

mod callbacks_support;
mod cleanup_slot;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use betterlite_config::credentials::CredentialValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::startup::set_resolver;
use betterlite_server_inference::router_preview_validation::catalog::AutoRouterCatalog as _;
use betterlite_server_management::model_team_assignment::types::ModelEviction as _;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::callbacks::{
    CallbackEntry, CallbackList, CallbackLists, CallbackState,
};
use crate::deployment_sync::lock;
use crate::deployment_sync::subscribers::{
    StartedSubscriber, SubscriberSlot, resync_callback, stop_tasks,
};
use callbacks_support::{MemoryCallbacks, logger_entry};
use support::{
    FakeSubscriber, Harness, Journal, auth_cache, complexity_row, config_item, dead_redis,
    generated_id, json_value, local_memory, model_row, sealed, stored_row,
};

// The prefetch, the row read, credentials, the router delete and add, general settings and the other objects, in order
#[tokio::test]
async fn reconcile_runs_steps_in_order() {
    let harness = Harness::new();
    let outcome = harness.add_deployment().await;
    assert_eq!(
        harness.journal.entries(),
        [
            "ui",
            "prefetch",
            "rows",
            "credentials",
            "config",
            "config",
            "config",
            "model_ids",
            "read:general_settings",
            "objects",
            "model_ids",
        ]
    );
    assert_eq!(
        harness.fakes.params.prefetched(),
        [
            "general_settings",
            "router_settings",
            "litellm_settings",
            "environment_variables",
            "anthropic_beta_headers_reload_config",
        ]
    );
    assert_eq!(outcome.still_desired, Some(BTreeSet::new()));
    assert_eq!(outcome.live_after, Some(BTreeSet::new()));
}

// The stored ui_settings row is read before the reconcile lock is taken, while another holder still owns it
#[tokio::test]
async fn ui_settings_sync_precedes_the_reconcile_lock() {
    let harness = Harness::new();
    harness.fakes.ui.hold();
    let guard = harness.lock.lock().await;
    let mut tasks = JoinSet::new();
    let sync = Arc::clone(&harness.sync);
    let _handle = tasks.spawn(async move { sync.add_deployment(None).await });
    timeout(
        Duration::from_secs(5),
        harness.fakes.ui.started().notified(),
    )
    .await
    .expect("the ui settings sync runs before the reconcile lock");
    drop(guard);
    harness.fakes.ui.release();
    let outcome = tasks
        .join_next()
        .await
        .expect("the reconcile finishes")
        .expect("the reconcile task does not panic");
    assert_eq!(harness.fakes.ui.calls(), 1);
    assert_eq!(outcome.still_desired, Some(BTreeSet::new()));
}

// None rows are a failed read, not an empty list: every deployment stays and no id is evicted
#[tokio::test]
async fn failed_row_read_keeps_deployments() {
    let harness = Harness::new();
    harness.fakes.rows.set_missing();
    harness.fakes.router.set_ids(&["db-1", "file-1"]);
    harness.fakes.router.set_db_model("file-1", false);
    let outcome = harness.add_deployment().await;
    assert_eq!(outcome.still_desired, None);
    assert_eq!(outcome.live_after, None);
    assert_eq!(
        harness.fakes.router.ids(),
        BTreeSet::from(["db-1".to_owned(), "file-1".to_owned()])
    );
    assert!(harness.fakes.router.upserted_ids().is_empty());
}

// A config read failure inside _update_llm_router keeps the model loading going with no search tools, and the callbacks are not touched, since LiteLLM only syncs them after a config that loaded
#[tokio::test]
async fn failed_update_config_read_skips_callbacks() {
    let harness = Harness::new();
    harness.fakes.config.set_values(BTreeMap::from([(
        "litellm_settings".to_owned(),
        json_value(r#"{"success_callback":["langfuse"]}"#),
    )]));
    harness.fakes.config.fail_calls(&[2]);
    harness.fakes.rows.set(vec![model_row("db-1")]);
    harness.fakes.router.set_ids(&["db-1"]);
    harness.fakes.router.set_db_model("db-1", true);
    let outcome = harness.add_deployment().await;
    assert_eq!(
        outcome.still_desired,
        Some(BTreeSet::from(["db-1".to_owned()]))
    );
    assert_eq!(
        outcome.live_after,
        Some(BTreeSet::from(["db-1".to_owned()]))
    );
    assert_eq!(harness.fakes.router.upserted_ids(), ["db-1"]);
    assert!(
        harness
            .fakes
            .callbacks
            .entries_of(CallbackList::SuccessCallback)
            .is_empty()
    );
}

// A config read failure inside _delete_deployment returns None: deletion is skipped, the add still runs
#[tokio::test]
async fn failed_delete_config_read_skips_deletion() {
    let harness = Harness::new();
    harness.fakes.config.fail_calls(&[3]);
    harness.fakes.rows.set(vec![model_row("db-1")]);
    harness.fakes.router.set_ids(&["db-1"]);
    let outcome = harness.add_deployment().await;
    assert_eq!(outcome.still_desired, None);
    assert_eq!(outcome.live_after, None);
    assert_eq!(harness.fakes.router.upserted_ids(), ["db-1"]);
    assert!(
        !harness
            .journal
            .entries()
            .iter()
            .any(|entry| entry.starts_with("delete:"))
    );
}

// A config without model_list keeps the deployments the file defined and drops the database ones
#[tokio::test]
async fn config_without_model_list_keeps_file_deployments() {
    let harness = Harness::new();
    harness.fakes.router.set_ids(&["db-1", "file-1"]);
    harness.fakes.router.set_db_model("db-1", true);
    harness.fakes.router.set_db_model("file-1", false);
    let outcome = harness.add_deployment().await;
    let kept = BTreeSet::from(["file-1".to_owned()]);
    assert_eq!(outcome.still_desired, Some(kept.clone()));
    assert_eq!(outcome.live_after, Some(kept.clone()));
    assert_eq!(harness.fakes.router.ids(), kept);
}

// _delete_deployment reads the router's ids once: the kept config ids come from the snapshot the delete loop walks
#[tokio::test]
async fn delete_uses_one_router_snapshot() {
    let harness = Harness::new();
    harness.fakes.router.set_db_model("file-1", false);
    harness.fakes.router.queue_model_ids(&[]);
    harness.fakes.router.queue_model_ids(&["file-1"]);
    let outcome = harness.add_deployment().await;
    assert_eq!(outcome.still_desired, Some(BTreeSet::new()));
    assert_eq!(
        outcome.live_after,
        Some(BTreeSet::from(["file-1".to_owned()]))
    );
    assert!(
        !harness
            .journal
            .entries()
            .iter()
            .any(|entry| entry == "delete:file-1")
    );
}

// _delete_deployment reads each config model's id: model_info.id as written, or the generated id over the params after os.environ resolution
#[tokio::test]
async fn config_model_ids_keep_file_deployments() {
    let harness = Harness::new();
    let model_list = json_value(
        r#"[{"model_name":"alpha","litellm_params":{"model":"gpt-3.5-turbo"},"model_info":{"id":"file-alpha"}},
           {"model_name":"beta","litellm_params":{"model":"gpt-3.5-turbo"}},
           {"model_name":"gamma","litellm_params":{"api_key":"os.environ/KEY"}}]"#,
    );
    harness
        .fakes
        .config
        .set_values(BTreeMap::from([("model_list".to_owned(), model_list)]));
    harness.set_env("KEY", "sk-secret").await;
    let beta_id = generated_id("beta", &[("model", "gpt-3.5-turbo")]);
    let gamma_id = generated_id("gamma", &[("api_key", "sk-secret")]);
    harness.fakes.router.set_ids(&["stale", "file-alpha"]);
    harness.fakes.router.add_id(&beta_id);
    harness.fakes.router.add_id(&gamma_id);
    harness.fakes.rows.set(vec![model_row("db-9")]);
    let outcome = harness.add_deployment().await;
    let expected = BTreeSet::from([
        "db-9".to_owned(),
        "file-alpha".to_owned(),
        beta_id,
        gamma_id,
    ]);
    assert_eq!(outcome.still_desired, Some(expected.clone()));
    assert_eq!(outcome.live_after, Some(expected));
    assert_eq!(
        harness
            .journal
            .entries()
            .into_iter()
            .filter(|entry| entry.starts_with("delete:"))
            .collect::<Vec<String>>(),
        ["delete:stale"]
    );
    assert_eq!(harness.fakes.router.upserted_ids(), ["db-9"]);
}

// A proxy with no router and a master key builds it from the decrypted rows
#[tokio::test]
async fn router_builds_from_decrypted_rows() {
    let harness = Harness::with_master_key();
    harness.fakes.router.set_exists(false);
    harness.fakes.rows.set(vec![model_row("db-1")]);
    let outcome = harness.add_deployment().await;
    assert_eq!(harness.fakes.router.builds(), [(1_usize, 0_usize)]);
    assert_eq!(outcome.still_desired, None);
    assert_eq!(outcome.live_after, None);
    assert_eq!(
        harness.fakes.router.ids(),
        BTreeSet::from(["db-1".to_owned()])
    );
}

// No rows and no search tools leave the router unbuilt
#[tokio::test]
async fn router_build_waits_for_rows_or_search_tools() {
    let harness = Harness::with_master_key();
    harness.fakes.router.set_exists(false);
    let outcome = harness.add_deployment().await;
    assert!(harness.fakes.router.builds().is_empty());
    assert_eq!(outcome.live_after, None);
    assert_eq!(harness.fakes.router.ids(), BTreeSet::new());
}

// Search tools alone are enough to build the router, since LiteLLM checks rows or tools
#[tokio::test]
async fn router_builds_from_search_tools_alone() {
    let harness = Harness::with_master_key();
    harness.fakes.router.set_exists(false);
    let tools =
        json_value(r#"[{"search_tool_name":"web","litellm_params":{"search_provider":"tavily"}}]"#);
    harness
        .fakes
        .config
        .set_values(BTreeMap::from([("search_tools".to_owned(), tools)]));
    let outcome = harness.add_deployment().await;
    assert_eq!(harness.fakes.router.builds(), [(0_usize, 1_usize)]);
    assert_eq!(outcome.still_desired, None);
}

// The general_settings row lands in the store and flips the live flag
#[tokio::test]
async fn general_settings_row_becomes_the_live_flag() {
    let harness = Harness::new();
    harness.fakes.params.set(
        "general_settings",
        json_value(r#"{"store_model_in_db": true}"#),
    );
    let _outcome = harness.add_deployment().await;
    assert!(harness.store_model_in_db().await);
    assert_eq!(
        harness.general("store_model_in_db").await,
        Some(json_value("true"))
    );
}

// should_load_db_object can switch models off: no row read, no router update, everything else still runs
#[tokio::test]
async fn models_absent_from_supported_objects_skips_the_router() {
    let harness = Harness::new();
    harness
        .set_general("supported_db_objects", json_value(r#"["teams"]"#))
        .await;
    let outcome = harness.add_deployment().await;
    let journal = harness.journal.entries();
    assert!(!journal.iter().any(|entry| entry == "rows"));
    assert!(!journal.iter().any(|entry| entry == "model_ids"));
    assert!(journal.iter().any(|entry| entry == "credentials"));
    assert!(journal.iter().any(|entry| entry == "objects"));
    assert_eq!(outcome.still_desired, None);
    assert_eq!(outcome.live_after, None);
}

// A known custom-logger callback goes into all four event lists once, and a second sync adds nothing
#[test]
fn callbacks_register_once_per_event() {
    let lists = Arc::new(MemoryCallbacks::default());
    let trait_lists: Arc<dyn CallbackLists> = Arc::<MemoryCallbacks>::clone(&lists);
    let mut state = CallbackState::new(trait_lists);
    let settings = json_value(
        r#"{"success_callback":["langfuse","langfuse"],"failure_callback":["langfuse"],"callbacks":["langfuse"]}"#,
    );
    state.sync(Some(&settings)).expect("the callbacks register");
    state
        .sync(Some(&settings))
        .expect("a second sync adds nothing");
    assert_eq!(
        lists.entries_of(CallbackList::SuccessCallback),
        [logger_entry("langfuse")]
    );
    assert_eq!(
        lists.entries_of(CallbackList::FailureCallback),
        [logger_entry("langfuse")]
    );
    assert_eq!(
        lists.entries_of(CallbackList::AsyncSuccessCallback),
        [logger_entry("langfuse")]
    );
    assert_eq!(
        lists.entries_of(CallbackList::AsyncFailureCallback),
        [logger_entry("langfuse")]
    );
    assert!(lists.entries_of(CallbackList::Callbacks).is_empty());
}

// A string that is not a known custom logger stays a string in the list its setting names
#[test]
fn callbacks_add_plain_names_to_their_lists() {
    let lists = Arc::new(MemoryCallbacks::default());
    let trait_lists: Arc<dyn CallbackLists> = Arc::<MemoryCallbacks>::clone(&lists);
    let mut state = CallbackState::new(trait_lists);
    let settings = json_value(
        r#"{"success_callback":["my_handler"],"failure_callback":["my_handler"],"callbacks":["my_handler"]}"#,
    );
    state.sync(Some(&settings)).expect("the callbacks register");
    assert_eq!(
        lists.entries_of(CallbackList::SuccessCallback),
        [CallbackEntry::Name("my_handler".to_owned())]
    );
    assert_eq!(
        lists.entries_of(CallbackList::FailureCallback),
        [CallbackEntry::Name("my_handler".to_owned())]
    );
    assert_eq!(
        lists.entries_of(CallbackList::Callbacks),
        [CallbackEntry::Name("my_handler".to_owned())]
    );
    assert!(
        lists
            .entries_of(CallbackList::AsyncSuccessCallback)
            .is_empty()
    );
}

// Removing a setting from the row undoes exactly its entries, and an empty config undoes the rest
#[test]
fn callbacks_undo_removed_settings() {
    let lists = Arc::new(MemoryCallbacks::default());
    let trait_lists: Arc<dyn CallbackLists> = Arc::<MemoryCallbacks>::clone(&lists);
    let mut state = CallbackState::new(trait_lists);
    let settings = json_value(
        r#"{"success_callback":["langfuse"],"failure_callback":["langfuse"],"callbacks":["langfuse"]}"#,
    );
    state.sync(Some(&settings)).expect("the callbacks register");
    let success_only = json_value(r#"{"success_callback":["langfuse"]}"#);
    state
        .sync(Some(&success_only))
        .expect("the removed callbacks unregister");
    assert_eq!(
        lists.entries_of(CallbackList::SuccessCallback),
        [logger_entry("langfuse")]
    );
    assert_eq!(
        lists.entries_of(CallbackList::AsyncSuccessCallback),
        [logger_entry("langfuse")]
    );
    assert!(lists.entries_of(CallbackList::FailureCallback).is_empty());
    assert!(
        lists
            .entries_of(CallbackList::AsyncFailureCallback)
            .is_empty()
    );
    state.sync(None).expect("an empty config undoes everything");
    assert!(lists.entries_of(CallbackList::SuccessCallback).is_empty());
    assert!(
        lists
            .entries_of(CallbackList::AsyncSuccessCallback)
            .is_empty()
    );
}

// Building the logger displaces the string that was already in the list, and the undo puts it back
#[test]
fn callbacks_restore_displaced_strings() {
    let lists = Arc::new(MemoryCallbacks::default());
    lists.seed(
        CallbackList::SuccessCallback,
        CallbackEntry::Name("langfuse".to_owned()),
    );
    let trait_lists: Arc<dyn CallbackLists> = Arc::<MemoryCallbacks>::clone(&lists);
    let mut state = CallbackState::new(trait_lists);
    let settings = json_value(r#"{"success_callback":["langfuse"]}"#);
    state
        .sync(Some(&settings))
        .expect("the logger replaces the name");
    assert_eq!(
        lists.entries_of(CallbackList::SuccessCallback),
        [logger_entry("langfuse")]
    );
    state
        .sync(Some(&json_value("{}")))
        .expect("the undo restores the name");
    assert_eq!(
        lists.entries_of(CallbackList::SuccessCallback),
        [CallbackEntry::Name("langfuse".to_owned())]
    );
    assert!(
        lists
            .entries_of(CallbackList::AsyncSuccessCallback)
            .is_empty()
    );
}

struct Built(String);

impl CallbackLogger for Built {
    fn callback_name(&self) -> &str {
        &self.0
    }
}

struct BuildAll;

impl LoggerResolver for BuildAll {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(Some(Arc::new(Built(name.to_owned()))))
    }
}

#[test]
fn pointfive_requires_configured_key_without_environment() {
    let registry = CallbackRegistry::new(100).with_resolver(Arc::new(BuildAll));
    let lists: Arc<dyn CallbackLists> =
        Arc::new(RegistryCallbackLists::new(Arc::new(RwLock::new(registry))));
    let mut state = CallbackState::new(Arc::clone(&lists));
    let missing = json_value(r#"{"failure_callback":["pointfive"]}"#);
    state.sync(Some(&missing)).unwrap();
    assert!(lists.entries().is_empty());
    let configured = json_value(
        r#"{"failure_callback":["pointfive"],"pointfive_params":{"api_key":"fixture"}}"#,
    );
    state.sync(Some(&configured)).unwrap();
    let logger = logger_entry("pointfive");
    assert_eq!(
        lists.entries(),
        [
            (CallbackList::FailureCallback, logger.clone()),
            (CallbackList::AsyncFailureCallback, logger),
        ]
    );
}

// proxy_server.py:7537-7543 keeps a name outside LiteLLM's compatible set as a string in its own list, even once the resolver could build it
#[test]
fn incompatible_name_stays_plain() {
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(100)));
    let lists: Arc<dyn CallbackLists> = Arc::new(RegistryCallbackLists::new(Arc::clone(&registry)));
    let mut state = CallbackState::new(Arc::clone(&lists));
    let settings = json_value(r#"{"success_callback":["my_handler","athina","langfuse"]}"#);
    state.sync(Some(&settings)).unwrap();
    let handler = CallbackEntry::Name("my_handler".to_owned());
    let plain = CallbackEntry::Name("athina".to_owned());
    let expected = [
        (CallbackList::SuccessCallback, handler),
        (CallbackList::SuccessCallback, plain.clone()),
    ];
    assert_eq!(lists.entries(), expected);
    set_resolver(&mut registry.write().unwrap(), Arc::new(BuildAll));
    state.sync(Some(&settings)).unwrap();
    let langfuse = (CallbackList::AsyncSuccessCallback, logger_entry("langfuse"));
    let entries = lists.entries();
    assert!(entries.contains(&langfuse));
    assert!(entries.contains(&(CallbackList::SuccessCallback, plain.clone())));
    let built = (CallbackList::AsyncSuccessCallback, logger_entry("athina"));
    assert!(!entries.contains(&built));
    let general = json_value(r#"{"callbacks":["athina"]}"#);
    state.sync(Some(&general)).unwrap();
    assert_eq!(lists.entries(), [(CallbackList::Callbacks, plain)]);
    state.sync(None).unwrap();
    assert!(lists.entries().is_empty());
}

// The row's other settings apply first, then routing_groups alone; its Target failure is logged and skipped
#[tokio::test]
async fn router_settings_ignore_invalid_routing_groups() {
    let harness = Harness::new();
    harness.fakes.params.set(
        "router_settings",
        json_value(
            r#"{"optional_pre_call_checks":{"enable":true},"routing_groups":[{"group_name":"g"}]}"#,
        ),
    );
    harness.fakes.router.fail_groups();
    let outcome = harness.add_deployment_with_db().await;
    let journal = harness.journal.entries();
    assert_eq!(
        journal
            .iter()
            .filter(|entry| entry.starts_with("target:"))
            .cloned()
            .collect::<Vec<String>>(),
        ["target:pre_call_checks", "target:routing_groups"]
    );
    assert_eq!(
        journal.iter().filter(|entry| *entry == "settings").count(),
        2
    );
    assert!(journal.iter().any(|entry| entry == "objects"));
    assert_eq!(outcome.still_desired, Some(BTreeSet::new()));
}

// Any other router settings error still aborts the reconcile after the router update
#[tokio::test]
async fn router_settings_error_stops_the_reconcile() {
    let harness = Harness::new();
    harness
        .fakes
        .params
        .set("router_settings", json_value(r#"{"num_retries":"many"}"#));
    let outcome = harness.add_deployment_with_db().await;
    let journal = harness.journal.entries();
    assert!(!journal.iter().any(|entry| entry == "objects"));
    assert!(!journal.iter().any(|entry| entry == "read:general_settings"));
    assert_eq!(outcome.still_desired, Some(BTreeSet::new()));
    assert_eq!(outcome.live_after, Some(BTreeSet::new()));
}

// get_credentials decrypts the rows, keeps what the database or the config names, and drops the rest
#[tokio::test]
async fn credentials_drop_unknown_and_decrypt_rows() {
    let harness = Harness::new();
    harness.fakes.registry.upsert_credentials(vec![
        config_item("keep"),
        config_item("config-only"),
        config_item("stale"),
    ]);
    let mut values = BTreeMap::new();
    let _previous = values.insert("api_key".to_owned(), JsonData::String(sealed("sk-keep")));
    harness
        .fakes
        .credentials
        .set(vec![stored_row("keep", values)]);
    harness.fakes.config.set_values(BTreeMap::from([(
        "credential_list".to_owned(),
        json_value(
            r#"[{"credential_name":"config-only","credential_info":{},"credential_values":{}}]"#,
        ),
    )]));
    let _outcome = harness.add_deployment().await;
    assert!(harness.fakes.registry.find_credential("stale").is_none());
    assert!(
        harness
            .fakes
            .registry
            .find_credential("config-only")
            .is_some()
    );
    let stored = harness.fakes.registry.get_credential_values("keep");
    assert_eq!(
        stored.0.get("api_key").map(CredentialValue::expose_json),
        Some(JsonData::String("sk-keep".to_owned()))
    );
}

// A failing credential read is logged and swallowed: the in-memory list keeps its entries
#[tokio::test]
async fn credentials_failure_keeps_the_registry() {
    let harness = Harness::new();
    harness
        .fakes
        .registry
        .upsert_credentials(vec![config_item("keep")]);
    harness.fakes.credentials.set_failing();
    let _outcome = harness.add_deployment().await;
    assert!(harness.fakes.registry.find_credential("keep").is_some());
    assert!(
        harness
            .journal
            .entries()
            .iter()
            .any(|entry| entry == "credentials")
    );
}

// sync_credentials and add_rows are the read-through steps and take no lock: they run while this test holds it
#[tokio::test]
async fn public_steps_run_under_the_callers_lock() {
    let harness = Harness::new();
    let guard = harness.lock.lock().await;
    timeout(
        Duration::from_secs(5),
        harness.sync.add_rows(vec![model_row("m2")]),
    )
    .await
    .expect("add_rows takes no lock")
    .expect("add_rows adds the row");
    timeout(Duration::from_secs(5), harness.sync.sync_credentials(None))
        .await
        .expect("sync_credentials takes no lock");
    drop(guard);
    assert_eq!(harness.fakes.router.upserted_ids(), ["m2"]);
}

// _add_deployment returns 0 without a router, so the read-through adds nothing either
#[tokio::test]
async fn add_rows_without_a_router_adds_nothing() {
    let harness = Harness::new();
    harness.fakes.router.set_exists(false);
    harness
        .sync
        .add_rows(vec![model_row("m2")])
        .await
        .expect("add_rows succeeds");
    assert!(harness.fakes.router.upserted_ids().is_empty());
}

// _add_deployment returns 0 without a router, and the reconcile then upserts no row
#[tokio::test]
async fn missing_router_adds_no_rows() {
    let harness = Harness::new();
    harness.fakes.router.set_exists(false);
    harness.fakes.rows.set(vec![model_row("db-1")]);
    let outcome = harness.add_deployment().await;
    assert_eq!(outcome.still_desired, None);
    assert_eq!(outcome.live_after, None);
    assert!(harness.fakes.router.upserted_ids().is_empty());
    assert!(harness.fakes.router.builds().is_empty());
}

// The slot's live subscriber: only tests look into the slot, so the accessor stays in the test tree
fn running_subscriber(slot: &SubscriberSlot) -> Option<Arc<dyn StartedSubscriber>> {
    lock(&slot.running).as_ref().map(Arc::clone)
}

// A failing stop is logged and swallowed, so shutdown keeps going
#[tokio::test]
async fn failing_subscriber_stop_does_not_break_shutdown() {
    let harness = Harness::new();
    let journal = Journal::default();
    let failing: Arc<dyn StartedSubscriber> = Arc::new(FakeSubscriber::failing(journal));
    harness.sync.config_sync.start_with(|| Some(failing));
    harness.sync.stop_config_sync().await;
    assert!(running_subscriber(&harness.sync.config_sync).is_none());
}

// Every successful row read rebuilds the catalog, and remove_catalog_entries drops the removed models
#[tokio::test]
async fn catalog_rebuilds_and_drops_removed_entries() {
    let harness = Harness::new();
    harness
        .fakes
        .rows
        .set(vec![complexity_row("router-1"), model_row("plain-1")]);
    let _outcome = harness.add_deployment().await;
    let catalog = harness
        .sync
        .catalog()
        .expect("a successful row read builds the catalog");
    assert_eq!(catalog.len(), 1);
    assert_eq!(
        catalog.first().map(|entry| entry.model_id.as_str()),
        Some("router-1")
    );
    harness
        .sync
        .remove_catalog_entries(&BTreeSet::from(["router-1".to_owned()]));
    assert_eq!(harness.sync.catalog().map(|entries| entries.len()), Some(0));
}

// The eviction drops the catalog entry and the live router deployment, and leaves an unloaded catalog None
#[tokio::test]
async fn model_eviction_drops_catalog_and_router_deployment() {
    let harness = Harness::new();
    let removed = BTreeSet::from(["router-1".to_owned()]);
    harness.sync.remove_catalog_entries(&removed);
    assert!(harness.sync.catalog().is_none());
    harness
        .fakes
        .rows
        .set(vec![complexity_row("router-1"), complexity_row("router-2")]);
    let _outcome = harness.add_deployment().await;
    harness.fakes.router.set_ids(&["router-1", "router-2"]);
    harness.sync.remove_catalog_entries(&removed);
    harness.sync.delete_deployment("router-1");
    let catalog = harness.sync.catalog().expect("the catalog stays loaded");
    let kept: Vec<&str> = catalog
        .iter()
        .map(|entry| entry.model_id.as_str())
        .collect();
    assert_eq!(kept, ["router-2"]);
    assert_eq!(
        harness.fakes.router.ids(),
        BTreeSet::from(["router-2".to_owned()])
    );
    assert!(
        harness
            .journal
            .entries()
            .contains(&String::from("delete:router-1"))
    );
}

// The slot runs its factory once, and a stop clears it so a later start builds a new subscriber
#[tokio::test]
async fn subscriber_slot_starts_once_and_clears_on_stop() {
    let journal = Journal::default();
    let slot = SubscriberSlot::default();
    let starts = AtomicUsize::new(0);
    let first: Arc<dyn StartedSubscriber> = Arc::new(FakeSubscriber::new(journal.clone()));
    slot.start_with(|| {
        let _previous = starts.fetch_add(1, Ordering::SeqCst);
        Some(Arc::clone(&first))
    });
    slot.start_with(|| {
        let _previous = starts.fetch_add(1, Ordering::SeqCst);
        None
    });
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(running_subscriber(&slot).is_some());
    slot.stop().await.expect("the stop succeeds");
    assert_eq!(journal.entries(), ["stop"]);
    assert!(running_subscriber(&slot).is_none());
    slot.stop().await.expect("a second stop is a no-op");
    assert_eq!(journal.entries(), ["stop"]);
}

// A failing stop surfaces its error and still clears the slot
#[tokio::test]
async fn subscriber_slot_reports_a_failed_stop() {
    let journal = Journal::default();
    let slot = SubscriberSlot::default();
    let failing: Arc<dyn StartedSubscriber> = Arc::new(FakeSubscriber::failing(journal.clone()));
    slot.start_with(|| Some(Arc::clone(&failing)));
    let error = slot.stop().await.expect_err("the stop error surfaces");
    assert!(error.source.is_panic());
    assert!(error.source.to_string().contains("stop failed"));
    assert!(running_subscriber(&slot).is_none());
}

// The stop waits for every spawned task, and a panicking task surfaces as its error
#[tokio::test]
async fn config_sync_stop_joins_tasks_and_reports_a_panic() {
    let (shutdown, mut receiver) = watch::channel(false);
    let finished = Arc::new(AtomicBool::new(false));
    let mut tasks = JoinSet::new();
    let finished_in_task = Arc::clone(&finished);
    tasks.spawn(async move {
        let _changed = receiver.changed().await;
        finished_in_task.store(true, Ordering::SeqCst);
    });
    stop_tasks(&shutdown, &Mutex::new(tasks))
        .await
        .expect("the task finishes on shutdown");
    assert!(finished.load(Ordering::SeqCst));

    let mut panicked = JoinSet::new();
    panicked.spawn(async { panic!("subscriber task panicked") });
    let error = stop_tasks(&shutdown, &Mutex::new(panicked))
        .await
        .expect_err("the join error surfaces");
    assert!(error.source.is_panic());
    assert!(error.to_string().contains("panicked"), "{error}");
}

// With Redis the config sync subscriber starts once and the second start leaves the running one alone
#[tokio::test]
async fn config_sync_subscriber_starts_once_with_redis() {
    let harness = Harness::new();
    let redis = dead_redis().await;
    harness.sync.start_config_sync(None, Some(&redis));
    let first =
        running_subscriber(&harness.sync.config_sync).expect("the config sync subscriber starts");
    harness.sync.start_config_sync(None, Some(&redis));
    let second =
        running_subscriber(&harness.sync.config_sync).expect("the subscriber is still running");
    assert!(Arc::ptr_eq(&first, &second));
    harness.sync.stop_config_sync().await;
    assert!(running_subscriber(&harness.sync.config_sync).is_none());
    harness.sync.stop_config_sync().await;
}

// The auth cache invalidation subscriber follows the same start-once and stop rules
#[tokio::test]
async fn auth_invalidation_subscriber_starts_once_with_redis() {
    let harness = Harness::new();
    let redis = dead_redis().await;
    harness.sync.start_auth_invalidation(
        Some(&redis),
        Arc::new(auth_cache()),
        vec![local_memory()],
        Vec::new(),
    );
    let first = running_subscriber(&harness.sync.auth_invalidation)
        .expect("the auth invalidation subscriber starts");
    harness.sync.start_auth_invalidation(
        Some(&redis),
        Arc::new(auth_cache()),
        vec![local_memory()],
        Vec::new(),
    );
    let second = running_subscriber(&harness.sync.auth_invalidation)
        .expect("the subscriber is still running");
    assert!(Arc::ptr_eq(&first, &second));
    harness.sync.stop_auth_invalidation().await;
    assert!(running_subscriber(&harness.sync.auth_invalidation).is_none());
}

// Without Redis neither subscriber starts, and both stops are no-ops
#[tokio::test]
async fn subscribers_stay_idle_without_redis() {
    let harness = Harness::new();
    harness.sync.start_config_sync(None, None);
    assert!(running_subscriber(&harness.sync.config_sync).is_none());
    harness.sync.start_auth_invalidation(
        None,
        Arc::new(auth_cache()),
        vec![local_memory()],
        Vec::new(),
    );
    assert!(running_subscriber(&harness.sync.auth_invalidation).is_none());
    harness.sync.stop_config_sync().await;
    harness.sync.stop_auth_invalidation().await;
}

// The subscriber's one callback reruns the whole reconcile
#[tokio::test]
async fn resync_callback_reruns_the_reconcile() {
    let harness = Harness::new();
    let callback = resync_callback(Arc::clone(&harness.sync), None);
    callback().await.expect("the resync callback succeeds");
    assert!(
        harness
            .journal
            .entries()
            .iter()
            .any(|entry| entry == "prefetch")
    );
}
