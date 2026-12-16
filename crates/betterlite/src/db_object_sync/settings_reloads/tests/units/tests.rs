#![cfg(test)]

#[path = "cancellation_tests.rs"]
mod cancellation;

#[path = "initialize_tests.rs"]
mod initialize;

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as _;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, PoisonError};
use std::task::Poll;
use std::thread;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_core::api::messages_native_execute::seams::PreRequestHook as _;
use betterlite_core::routes::CallType;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::database_faults::reconnect::DbReconnect as _;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::reload_schedule::evictor::ConfigParamEvictor as _;
use betterlite_db::table_ops::{OperationCallType, TableFailureEvent, TableOpsError};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as RequestObject;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server::proxy_logging::state::callbacks;
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    HeaderHooks, HeadersContext, HookOverrides, PostCallHooks, PreCallReturn, RequestHooks,
    StreamingHooks,
};
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_ops::config_param_cache::{CONFIG_CACHE_PREFIX, ConfigParamCache};
use betterlite_server_ops::db_settings_reload::SettingsReloadError;
use betterlite_server_ops::db_settings_reload::ports::{
    SecretManagerSelection, SemanticFilterConfig, SemanticFilterReload as _, SettingsRows as _,
    WebsearchInterception as _,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use rstest::rstest;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::support::{FakeRuntime, Harness, dual_cache};
use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::settings_reloads::evictor::CacheEvictor;
use crate::db_object_sync::settings_reloads::rows::{availability_snapshot, native_fault};
use crate::db_object_sync::settings_reloads::secret_manager::{
    RETIRE_QUEUE_CAPACITY, RetireWorker, RetireWorkerError, SelectingSecretManager, system_name,
};
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;

#[tokio::test]
async fn retains_the_deployment_cipher_and_warning_memory() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let reloader = reloads.reloader.lock().await;
    assert!(Arc::ptr_eq(&harness.cipher, &reloader.cipher));
    assert!(Arc::ptr_eq(&harness.warnings, &reloader.warnings));
    let warnings = Arc::clone(&reloader.warnings);
    drop(reloader);
    assert!(harness.warnings.first_stdio_flag());
    assert!(!warnings.first_stdio_flag());
    reloads.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_uses_policy_defaults_and_checks_the_pool() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let mut reconnect = reloads.reloader.lock().await.reconnect.take().unwrap();
    assert_eq!(reconnect.reconnect_timeout_seconds(), None);
    assert_eq!(reconnect.reconnect_lock_timeout_seconds(), None);
    let error = reconnect
        .attempt_db_reconnect("settings", 2.0_f64, 0.1_f64)
        .await
        .unwrap_err();
    assert_eq!(error.error_type, ErrorType::Connect);
    reloads.shutdown().await.unwrap();
}

#[tokio::test]
async fn table_ports_use_the_noop_retry_helpers() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let table = reloads.ports.table_ports(reloads.ports.failures.as_ref());
    assert_eq!(table.jitter.uniform_nanos(500), 0);
    let error: TableOpsError<Infallible> = TableOpsError::NoDbConnected;
    let event = TableFailureEvent {
        call_type: OperationCallType::GetData,
        error: &error,
        traceback: String::new(),
        duration: Duration::ZERO,
    };
    table.sink.record(event).await;
    table.invalidator.invalidate_param("param").await;
    reloads.shutdown().await.unwrap();
}

#[test]
fn availability_snapshot_copies_both_flags() {
    let original = Availability::default();
    original.reader_unavailable.store(true, Ordering::SeqCst);
    let snapshot = availability_snapshot(&original);
    snapshot.writer_unavailable.store(true, Ordering::SeqCst);
    assert!(snapshot.reader_unavailable.load(Ordering::SeqCst));
    assert!(snapshot.writer_unavailable.load(Ordering::SeqCst));
    assert!(!original.writer_unavailable.load(Ordering::SeqCst));
    original.reader_unavailable.store(false, Ordering::SeqCst);
    assert!(snapshot.reader_unavailable.load(Ordering::SeqCst));
}

#[test]
fn native_fault_maps_transport_errors_to_connect() {
    let transport: NativeDbError = NativeDbError::NoDbConnected;
    let fault = native_fault(&transport);
    assert_eq!(fault.error_type, ErrorType::Connect);
    assert!(fault.message.contains("No DB Connected"));
    let other: NativeDbError = NativeDbError::CreateNull;
    let other_fault = native_fault(&other);
    assert_eq!(other_fault.error_type, ErrorType::Other);
    assert_eq!(other_fault.message, "create returned no model");
}

#[rstest]
#[case::aws_kms(KeyManagementSystem::AwsKms, "aws_kms")]
#[case::aws_secret_manager(KeyManagementSystem::AwsSecretManager, "aws_secret_manager")]
#[case::google_secret_manager(KeyManagementSystem::GoogleSecretManager, "google_secret_manager")]
#[case::google_kms(KeyManagementSystem::GoogleKms, "google_kms")]
#[case::hashicorp_vault(KeyManagementSystem::HashicorpVault, "hashicorp_vault")]
#[case::cyberark(KeyManagementSystem::Cyberark, "cyberark")]
#[case::azure_key_vault(KeyManagementSystem::AzureKeyVault, "azure_key_vault")]
#[case::local(KeyManagementSystem::Local, "local")]
#[case::custom(KeyManagementSystem::Custom, "custom")]
fn system_name_maps_every_key_management_system(
    #[case] system: KeyManagementSystem,
    #[case] expected: &str,
) {
    assert_eq!(system_name(system), expected);
}

#[test]
fn selecting_secret_manager_tracks_and_drops_the_active_manager() {
    let lookup = SecretLookup::environment_only();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    assert_eq!(selection.active_manager(), None);
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned())]),
    };
    selection.worker.preflight().unwrap();
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("vault credentials select a manager");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    check_rejected_selection(&mut selection, &vault);
    selection.drop_active_manager();
    assert_eq!(selection.active_manager(), None);
}

#[test]
fn selection_installs_and_drops_through_the_lookup_cell() {
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([
            (
                "HCP_VAULT_ADDR".to_owned(),
                "http://vault.test:8200".to_owned(),
            ),
            ("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned()),
        ]),
    };
    selection.worker.preflight().unwrap();
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("vault credentials select a manager");
    let installed = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = installed
        .as_ref()
        .expect("the clone sees the installed manager");
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    selection.drop_active_manager();
    let dropped = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(dropped.is_none());
    assert_eq!(selection.active_manager(), None);
}

struct RetirementProbe {
    notify_drop: Option<oneshot::Sender<()>>,
    ran_on_runtime: Arc<AtomicBool>,
    gate: Option<oneshot::Receiver<()>>,
    dropped: Arc<AtomicUsize>,
}

impl Drop for RetirementProbe {
    fn drop(&mut self) {
        if Handle::try_current().is_ok() {
            self.ran_on_runtime.store(true, Ordering::SeqCst);
        }
        self.dropped.fetch_add(1, Ordering::SeqCst);
        if let Some(notify_drop) = self.notify_drop.take() {
            let _sent = notify_drop.send(());
        }
        if let Some(gate) = self.gate.take() {
            let _released = gate.blocking_recv();
        }
    }
}

impl CustomSecretManager for RetirementProbe {
    fn secret_manager_name(&self) -> &'static str {
        "retirement-probe"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
        _optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result: Result<Option<SecretString>, CustomSecretError> = Ok(None);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        _secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(None)
    }
}

struct ProbeHandle {
    finished: oneshot::Receiver<()>,
    ran_on_runtime: Arc<AtomicBool>,
}

fn probe_state(
    gate: Option<oneshot::Receiver<()>>,
    dropped: Arc<AtomicUsize>,
    ran_on_runtime: Arc<AtomicBool>,
) -> (ManagerState, oneshot::Receiver<()>) {
    let (notify_drop, finished) = oneshot::channel();
    let probe = RetirementProbe {
        notify_drop: Some(notify_drop),
        ran_on_runtime,
        gate,
        dropped,
    };
    let client: Arc<dyn CustomSecretManager> = Arc::new(probe);
    let state = ManagerState {
        client: SecretManagerClient::Custom(client),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
    };
    (state, finished)
}

fn probe_manager(gate: Option<oneshot::Receiver<()>>) -> (ManagerState, ProbeHandle) {
    let dropped = Arc::new(AtomicUsize::new(0));
    let ran_on_runtime = Arc::new(AtomicBool::new(false));
    let (state, finished) = probe_state(gate, dropped, Arc::clone(&ran_on_runtime));
    (
        state,
        ProbeHandle {
            finished,
            ran_on_runtime,
        },
    )
}

async fn retired_off_runtime(probe: ProbeHandle) -> bool {
    timeout(Duration::from_secs(5), probe.finished)
        .await
        .expect("the retired manager drops off the runtime")
        .expect("the retirement probe reports its drop");
    !probe.ran_on_runtime.load(Ordering::SeqCst)
}

#[tokio::test]
async fn clearing_retires_the_previous_manager_off_the_runtime() {
    let lookup = SecretLookup::environment_only();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let (manager, probe) = probe_manager(None);
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    selection.worker.preflight().unwrap();
    selection.drop_active_manager();
    assert!(
        lookup
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
    assert!(retired_off_runtime(probe).await);
    let (control, worker) = selection.into_control();
    worker.preflight().unwrap();
    timeout(Duration::from_secs(5), worker.shutdown(control))
        .await
        .expect("shutdown finishes within the timeout")
        .expect("the retirement worker joins");
}

#[tokio::test]
async fn replacing_retires_the_previous_manager_off_the_runtime() {
    let lookup = SecretLookup::environment_only();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let (manager, probe) = probe_manager(None);
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned())]),
    };
    selection.worker.preflight().unwrap();
    selection
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect("vault credentials select a manager");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    assert!(retired_off_runtime(probe).await);
    let (control, worker) = selection.into_control();
    worker.preflight().unwrap();
    timeout(Duration::from_secs(5), worker.shutdown(control))
        .await
        .expect("shutdown finishes within the timeout")
        .expect("the retirement worker joins");
}

#[test]
fn dropping_the_selection_drains_a_retiring_manager() {
    let lookup = SecretLookup::environment_only();
    let (gate_sender, gate) = oneshot::channel();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let (manager, probe) = probe_manager(Some(gate));
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    selection.worker.preflight().unwrap();
    selection.drop_active_manager();
    probe
        .finished
        .blocking_recv()
        .expect("the retirement worker starts");
    let (finished, finished_rx) = sync_channel(1);
    let dropper = thread::Builder::new()
        .name("selection-dropper".to_owned())
        .spawn(move || {
            drop(selection);
            let _sent = finished.try_send(());
        })
        .expect("the dropper thread starts");
    assert!(
        finished_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    let _released = gate_sender.send(());
    finished_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the selection drop waits for the retiring worker");
    dropper.join().unwrap();
    assert!(!probe.ran_on_runtime.load(Ordering::SeqCst));
}

fn fill_retirement_queue(
    lookup: &SecretLookup,
    selection: &mut dyn SecretManagerSelection,
    worker: &RetireWorker,
    dropped: &Arc<AtomicUsize>,
    ran_on_runtime: &Arc<AtomicBool>,
) {
    for remaining in (1..=RETIRE_QUEUE_CAPACITY).rev() {
        assert_eq!(worker.preflight().is_ok(), remaining >= 2_usize);
        let (manager, _queued_handle) =
            probe_state(None, Arc::clone(dropped), Arc::clone(ran_on_runtime));
        *lookup
            .manager
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
        selection.drop_active_manager();
        assert!(
            lookup
                .manager
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
    }
}

#[tokio::test]
async fn saturated_retirement_queue_refuses_a_drop_and_shutdown_drains_it() {
    let lookup = SecretLookup::environment_only();
    let (gate_sender, gate) = oneshot::channel();
    let dropped = Arc::new(AtomicUsize::new(0));
    let ran_on_runtime = Arc::new(AtomicBool::new(false));
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let (first, first_finished) = probe_state(
        Some(gate),
        Arc::clone(&dropped),
        Arc::clone(&ran_on_runtime),
    );
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(first));
    selection.worker.preflight().unwrap();
    selection.drop_active_manager();
    timeout(Duration::from_secs(5), first_finished)
        .await
        .expect("the first retirement starts")
        .expect("the first probe notifies its drop");
    let (mut control, worker) = selection.into_control();
    fill_retirement_queue(
        &lookup,
        control.as_mut(),
        &worker,
        &dropped,
        &ran_on_runtime,
    );
    check_refused_changes(&lookup, control.as_mut(), &dropped, &ran_on_runtime);
    assert!(matches!(
        worker.preflight(),
        Err(RetireWorkerError::Saturated)
    ));
    check_shutdown_waits(worker.shutdown(control), gate_sender).await;
    check_drained_queue(&lookup, &dropped, &ran_on_runtime);
}

fn check_refused_changes(
    lookup: &SecretLookup,
    control: &mut dyn SecretManagerSelection,
    dropped: &Arc<AtomicUsize>,
    ran_on_runtime: &Arc<AtomicBool>,
) {
    let (refused, _refused_handle) =
        probe_state(None, Arc::clone(dropped), Arc::clone(ran_on_runtime));
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(refused));
    control.drop_active_manager();
    assert_eq!(control.active_manager(), Some(KeyManagementSystem::Custom));
    assert_eq!(dropped.load(Ordering::SeqCst), 1_usize);
    let vault = EnvironmentSnapshot {
        values: BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned())]),
    };
    let refusal = control
        .initialize(KeyManagementSystem::HashicorpVault, &vault)
        .expect_err("a full retirement queue refuses a direct initialization");
    assert_eq!(refusal.message, RetireWorkerError::Saturated.to_string());
    assert_eq!(control.active_manager(), Some(KeyManagementSystem::Custom));
}

async fn check_shutdown_waits<Shutdown>(completion: Shutdown, gate_sender: oneshot::Sender<()>)
where
    Shutdown: Future<Output = Result<(), RetireWorkerError>>,
{
    let mut shutdown = Box::pin(completion);
    let pending =
        poll_fn(|context| Poll::Ready(shutdown.as_mut().poll(context).is_pending())).await;
    assert!(pending, "shutdown waits for the retirement worker");
    gate_sender.send(()).unwrap();
    timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown finishes within the timeout")
        .expect("the retirement worker joins");
}

fn check_drained_queue(lookup: &SecretLookup, dropped: &AtomicUsize, ran_on_runtime: &AtomicBool) {
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        RETIRE_QUEUE_CAPACITY + 1_usize
    );
    assert!(!ran_on_runtime.load(Ordering::SeqCst));
    let remaining = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        remaining
            .as_ref()
            .is_some_and(|state| state.system == Some(KeyManagementSystem::Custom))
    );
}

#[test]
fn closed_retirement_channel_is_distinct_from_saturation() {
    let (sender, receiver) = mpsc::channel::<Arc<ManagerState>>(1);
    drop(receiver);
    let worker = RetireWorker {
        sender: Some(sender),
        worker_thread: None,
        slots: Arc::default(),
    };
    assert!(matches!(worker.preflight(), Err(RetireWorkerError::Closed)));
}

#[tokio::test]
async fn shutdown_waits_for_a_pending_manager_retirement() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (release, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    reloads.retirement.preflight().unwrap();
    reloads.reloader.lock().await.control.drop_active_manager();
    assert!(retired_off_runtime(probe).await);
    check_shutdown_waits(reloads.shutdown(), release).await;
    assert!(harness.lookup.manager.read().unwrap().is_none());
}

#[tokio::test]
async fn shutdown_drops_the_last_populated_cell_on_a_blocking_thread() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (release, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    let cell = Arc::downgrade(&harness.lookup.manager);
    drop(harness);
    assert_eq!(cell.strong_count(), 1);
    // The probe's blocking_recv would panic if the final drop ran on the executor.
    check_shutdown_waits(reloads.shutdown(), release).await;
    probe.finished.await.unwrap();
    assert!(cell.upgrade().is_none());
}

#[tokio::test]
async fn busy_worker_preserves_the_override_until_the_next_reload() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let (gate_sender, gate) = oneshot::channel();
    let (manager, probe) = probe_manager(Some(gate));
    *harness.lookup.manager.write().unwrap() = Some(Arc::new(manager));
    reloads.retirement.preflight().unwrap();
    reloads.reloader.lock().await.control.drop_active_manager();
    assert!(retired_off_runtime(probe).await);
    let mut guard = reloads.reloader.lock().await;
    fill_retirement_queue(
        &harness.lookup,
        guard.control.as_mut(),
        &reloads.retirement,
        &Arc::default(),
        &Arc::default(),
    );
    assert!(matches!(
        reloads.retirement.preflight(),
        Err(RetireWorkerError::Saturated)
    ));
    let marker = JsonValue::Bool(true);
    guard.state.vault_last_config = Some(marker.clone());
    guard.state.cyberark_last_config = Some(marker.clone());
    drop(guard);
    let (logs, _guard) = capture_logs();
    reloads.reload_vault_config().await;
    reloads.reload_cyberark_config().await;
    assert_eq!(
        logs.contents()
            .matches("deferring secret manager reload")
            .count(),
        2
    );
    let retained = reloads.reloader.lock().await;
    assert_eq!(retained.state.vault_last_config.as_ref(), Some(&marker));
    assert_eq!(retained.state.cyberark_last_config.as_ref(), Some(&marker));
    drop(retained);
    check_shutdown_waits(reloads.shutdown(), gate_sender).await;
}

fn check_rejected_selection(selection: &mut SelectingSecretManager, vault: &EnvironmentSnapshot) {
    selection.worker.preflight().unwrap();
    let local = selection
        .initialize(KeyManagementSystem::Local, vault)
        .expect_err("local has no manager");
    assert_eq!(local.message, "Invalid Key Management System selected");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    let refused = selection
        .initialize(
            KeyManagementSystem::HashicorpVault,
            &EnvironmentSnapshot::default(),
        )
        .expect_err("vault needs a credential");
    assert_eq!(
        refused.message,
        "initializing the Vault secret manager failed"
    );
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
}

#[tokio::test]
async fn cache_evictor_deletes_the_prefixed_key() {
    let dual = dual_cache();
    let key = format!("{CONFIG_CACHE_PREFIX}some_param");
    let cache = ConfigParamCache {
        cache: &dual,
        ttl_seconds: 60.0_f64,
    };
    let evictor = CacheEvictor { cache: &cache };
    dual.async_set_cache(
        &key,
        &Json::Text("cached".to_owned()),
        CacheOptions {
            ttl: Some(60.0_f64),
            local_only: false,
            refresh_ttl: false,
        },
    )
    .await;
    assert!(dual.async_get_cache(&key, false).await.is_some());
    evictor
        .evict_param("some_param")
        .await
        .expect("the key evicts");
    assert!(dual.async_get_cache(&key, false).await.is_none());
}

#[tokio::test]
async fn semantic_filter_slot_builds_with_the_resolved_config() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: Some("embed".to_owned()),
        top_k: Some(7_i64),
        similarity_threshold: Some(0.8_f64),
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    assert!(slot.is_ready().await);
    let built = runtime.settings();
    assert_eq!(built.len(), 1);
    assert!(built[0].enabled);
    assert_eq!(built[0].embedding_model, "embed");
    assert_eq!(built[0].top_k, 7_usize);
    assert_eq!(built[0].similarity_threshold.to_bits(), 0.8_f64.to_bits());
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].class_name(), "SemanticToolFilterHook");
}

#[tokio::test]
async fn semantic_filter_callback_has_lifecycle_overrides() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks {
                response_headers: true,
                accepts_call_info: false,
            },
            streaming: StreamingHooks::default(),
        }
    );
    assert!(!listed[0].is_base_logger());
    assert!(!listed[0].enforces_request_content());
    assert!(!listed[0].use_native_lifecycle_hooks());
    assert!(listed[0].guardrail().is_none());
}

#[tokio::test]
async fn semantic_filter_callback_passes_requests() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut request = RequestObject::new();
    assert_eq!(
        listed[0]
            .pre_call(&principal, &mut request, CallType::Completion)
            .await
            .expect("requests without tools pass through"),
        PreCallReturn::Unchanged
    );
}

#[tokio::test]
async fn semantic_filter_callback_sets_response_header() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    let listed = callbacks::callbacks(proxy.logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
        .expect("the empty auth fixture builds");
    let mut metadata = RequestObject::new();
    metadata.insert(
        "litellm_semantic_filter_stats".to_owned(),
        JsonValue::String("3->2".to_owned()),
    );
    let mut request_with_metadata = RequestObject::new();
    request_with_metadata.insert("metadata".to_owned(), JsonValue::Object(metadata));
    let headers = listed[0]
        .response_headers(
            &request_with_metadata,
            &principal,
            &JsonValue::Null,
            &HeadersContext::default(),
        )
        .await
        .expect("semantic filter headers are returned");
    assert_eq!(
        headers.get("x-litellm-semantic-filter").map(String::as_str),
        Some("3->2")
    );
}

#[tokio::test]
async fn semantic_filter_slot_clears_and_refuses_without_enabled_or_router() {
    let (logs, _guard) = capture_logs();
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(false));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let mut config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(slot.rebuild(&config, Some(&router)).await);
    assert_eq!(callbacks::callbacks(proxy.logging.as_ref()).await.len(), 1);
    assert!(!slot.rebuild(&config, None).await);
    assert!(!slot.is_ready().await);
    assert!(
        callbacks::callbacks(proxy.logging.as_ref())
            .await
            .is_empty()
    );
    config.enabled = false;
    assert!(!slot.rebuild(&config, Some(&router)).await);
    assert!(!slot.is_ready().await);
    assert_eq!(runtime.builds(), 1);
    assert!(
        logs.contents()
            .contains("Cannot initialize semantic filter: llm_router is None")
    );
}

#[tokio::test]
async fn semantic_filter_slot_reports_a_failed_build() {
    let (logs, _guard) = capture_logs();
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let slot = SemanticFilterSlotReload::new(proxy.logging.as_ref());
    let runtime = Arc::new(FakeRuntime::new(true));
    let router: Arc<dyn SemanticFilterRuntime> = Arc::<FakeRuntime>::clone(&runtime);
    let config = SemanticFilterConfig {
        enabled: true,
        embedding_model: None,
        top_k: None,
        similarity_threshold: None,
    };
    assert!(!slot.rebuild(&config, Some(&router)).await);
    assert!(!slot.is_ready().await);
    assert!(
        callbacks::callbacks(proxy.logging.as_ref())
            .await
            .is_empty()
    );
    assert_eq!(runtime.builds(), 1);
    assert!(
        logs.contents()
            .contains("Failed to initialize MCP semantic tool filter:")
    );
}

#[tokio::test]
async fn websearch_callbacks_install_a_request_hook() {
    let proxy = test_proxy_logging().expect("the proxy logging builds");
    let logging = proxy.logging;
    let websearch = WebsearchCallbacks::new(logging.as_ref());
    assert!(!websearch.is_registered());
    assert!(callbacks::callbacks(logging.as_ref()).await.is_empty());
    let params = WebsearchParams {
        enabled_providers: vec!["bedrock".to_owned()],
        search_tool_name: Some("search".to_owned()),
        max_agentic_loops: None,
    };
    websearch.apply(Some(&params));
    assert!(websearch.is_registered());
    assert_eq!(websearch.callback_name(), "WebSearchInterceptionLogger");
    let listed = callbacks::callbacks(logging.as_ref()).await;
    assert_eq!(listed.len(), 1);
    let entry = &listed[0];
    assert_eq!(entry.class_name(), "WebSearchInterceptionLogger");
    assert!(entry.overrides().request.pre_call);
    assert!(!entry.is_base_logger());
    assert!(!entry.enforces_request_content());
    assert!(!entry.use_native_lifecycle_hooks());
    assert!(entry.guardrail().is_none());
    websearch.apply(None);
    assert!(!websearch.is_registered());
    assert!(callbacks::callbacks(logging.as_ref()).await.is_empty());
}

#[tokio::test]
async fn read_failures_retain_the_cache_and_override_sources() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    let cache = SettingsReloadError::from(reloads.litellm_settings().await.unwrap_err());
    assert!(cache.source().unwrap().is::<ConfigParamCacheError>());
    let failed = reloads
        .config_override(OverrideKind::CyberArk)
        .await
        .unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Other);
    let error = SettingsReloadError::from(failed);
    assert!(error.source().unwrap().is::<TableOpsError<Infallible>>());
    reloads.shutdown().await.unwrap();
}

#[tokio::test]
async fn override_read_classifies_pool_failures_without_losing_the_source() {
    let harness = Harness::start(None).await;
    let dual = dual_cache();
    let reloads = harness.reloads(&dual);
    harness
        .database()
        .handle
        .store
        .pool
        .as_ref()
        .unwrap()
        .close();
    let cache = reloads.litellm_settings().await.unwrap_err();
    assert_eq!(cache.database.error_type, ErrorType::Connect);
    assert!(matches!(
        cache.source.database_source(),
        Some(NativeDbError::Pool { .. })
    ));
    let failed = reloads
        .config_override(OverrideKind::HashicorpVault)
        .await
        .unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Connect);
    let source = failed
        .source()
        .unwrap()
        .downcast_ref::<TableOpsError<Infallible>>()
        .unwrap();
    assert!(matches!(
        source.database_source(),
        Some(NativeDbError::Pool { .. })
    ));
    reloads.shutdown().await.unwrap();
    harness.close().await;
}

#[tokio::test]
async fn malformed_cached_settings_preserve_the_decoder_error() {
    let harness = Harness::unconnected(None);
    let dual = dual_cache();
    let key = format!("{CONFIG_CACHE_PREFIX}litellm_settings");
    let incomplete: Json = serde_json::from_str("{}").unwrap();
    dual.async_set_cache(
        &key,
        &incomplete,
        CacheOptions {
            ttl: Some(60.0_f64),
            local_only: false,
            refresh_ttl: false,
        },
    )
    .await;
    let reloads = harness.reloads(&dual);
    let failed = reloads.litellm_settings().await.unwrap_err();
    assert_eq!(failed.database.error_type, ErrorType::Other);
    let error = SettingsReloadError::from(failed);
    let cache = error.source().unwrap();
    assert!(matches!(
        cache.downcast_ref::<ConfigParamCacheError>(),
        Some(ConfigParamCacheError::Decode { .. })
    ));
    assert!(cache.source().unwrap().is::<serde_json::Error>());
    reloads.shutdown().await.unwrap();
}
