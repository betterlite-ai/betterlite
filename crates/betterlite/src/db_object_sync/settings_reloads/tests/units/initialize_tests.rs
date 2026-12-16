#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::key_management_settings::Settings;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_ops::db_settings_reload::ports::SecretManagerSelection as _;
use secrecy::ExposeSecret as _;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::config_boot::error::ConfigBootError;
use crate::db_object_sync::settings_reloads::secret_manager::{
    DirectInitializeError, RETIRE_QUEUE_CAPACITY, RetireWorker, RetireWorkerError,
    SelectingSecretManager,
};

#[test]
fn direct_initialize_selects_the_vault_manager_without_preflight() {
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let vault = vault_environment();
    selection
        .initialize_direct(KeyManagementSystem::HashicorpVault, &vault)
        .expect("a direct initialize reserves its own retirement permit");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    let installed = mirror
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let manager = installed
        .as_ref()
        .expect("the clone sees the Vault manager");
    assert_eq!(manager.system, Some(KeyManagementSystem::HashicorpVault));
    let refused = selection
        .initialize_direct(KeyManagementSystem::Local, &vault)
        .expect_err("local has no manager");
    assert!(matches!(
        refused,
        DirectInitializeError::Select(ConfigBootError::InvalidKeyManagementSystem)
    ));
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
}

#[test]
fn direct_initialize_can_clear_the_installed_manager() {
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    selection
        .initialize_direct(KeyManagementSystem::HashicorpVault, &vault_environment())
        .expect("a direct initialize installs the Vault manager");
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    selection.drop_active_manager();
    assert_eq!(selection.active_manager(), None);
    let variables = BTreeMap::from([("db-password".to_owned(), "env-value".to_owned())]);
    let local = mirror
        .get_secret(&variables, "db-password", None)
        .expect("the cleared clone reads the environment");
    let Some(SecretValue::Text(text)) = local else {
        panic!("the environment value resolves as text");
    };
    assert_eq!(text.expose_secret(), "env-value");
}

#[test]
fn direct_initialize_reports_a_closed_worker_as_a_typed_source() {
    let (sender, receiver) = mpsc::channel(1);
    drop(receiver);
    let lookup = SecretLookup::environment_only();
    let mirror = lookup.clone();
    let selection = SelectingSecretManager {
        manager: Arc::clone(&lookup.manager),
        settings: Settings::default(),
        ssl_verify: None,
        worker: RetireWorker {
            sender: Some(sender),
            slots: Arc::default(),
            lifecycle: Arc::default(),
        },
        preflighted_only: false,
    };
    let refusal = selection
        .initialize_direct(KeyManagementSystem::HashicorpVault, &vault_environment())
        .expect_err("a closed retirement worker refuses a direct initialization");
    assert!(matches!(
        refusal,
        DirectInitializeError::Retire(RetireWorkerError::Closed)
    ));
    assert_eq!(selection.active_manager(), None);
    assert!(
        mirror
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
}

struct SaturatedSelection {
    lookup: SecretLookup,
    selection: SelectingSecretManager,
    gate_sender: oneshot::Sender<()>,
    dropped: Arc<AtomicUsize>,
    ran_on_runtime: Arc<AtomicBool>,
}

fn install_probe(
    lookup: &SecretLookup,
    gate: Option<oneshot::Receiver<()>>,
    dropped: &Arc<AtomicUsize>,
    ran_on_runtime: &Arc<AtomicBool>,
) -> oneshot::Receiver<()> {
    let (manager, finished) =
        super::probe_state(gate, Arc::clone(dropped), Arc::clone(ran_on_runtime));
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager));
    finished
}

async fn saturated_selection() -> SaturatedSelection {
    let lookup = SecretLookup::environment_only();
    let mut selection =
        SelectingSecretManager::new(Arc::clone(&lookup.manager), Settings::default(), None)
            .expect("the retirement worker starts");
    let (gate_sender, gate) = oneshot::channel();
    let dropped = Arc::new(AtomicUsize::new(0));
    let ran_on_runtime = Arc::new(AtomicBool::new(false));
    let first_finished = install_probe(&lookup, Some(gate), &dropped, &ran_on_runtime);
    selection.worker.preflight().unwrap();
    selection.drop_active_manager();
    timeout(Duration::from_secs(5), first_finished)
        .await
        .expect("the first retirement starts")
        .expect("the first probe notifies its drop");
    let retirement = selection.worker.clone();
    super::fill_retirement_queue(
        &lookup,
        &mut selection,
        &retirement,
        &dropped,
        &ran_on_runtime,
    );
    assert!(matches!(
        retirement.preflight(),
        Err(RetireWorkerError::Saturated)
    ));
    drop(retirement);
    SaturatedSelection {
        lookup,
        selection,
        gate_sender,
        dropped,
        ran_on_runtime,
    }
}

#[tokio::test]
async fn direct_initialize_reports_a_saturated_queue_as_a_typed_source() {
    let SaturatedSelection {
        lookup,
        selection,
        gate_sender,
        dropped,
        ran_on_runtime,
    } = saturated_selection().await;
    let vault = vault_environment();
    let _pending_handle = install_probe(&lookup, None, &dropped, &ran_on_runtime);
    selection
        .initialize_direct(KeyManagementSystem::HashicorpVault, &vault)
        .expect("the last retirement slot accepts one replacement");
    let _refused_handle = install_probe(&lookup, None, &dropped, &ran_on_runtime);
    let refusal = selection
        .initialize_direct(KeyManagementSystem::HashicorpVault, &vault)
        .expect_err("a full retirement queue refuses a direct initialization");
    assert!(matches!(
        refusal,
        DirectInitializeError::Retire(RetireWorkerError::Saturated)
    ));
    assert_eq!(
        selection.active_manager(),
        Some(KeyManagementSystem::Custom)
    );
    let (control, worker) = selection.into_control();
    super::check_shutdown_waits(worker.shutdown(Some(control)), gate_sender).await;
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        RETIRE_QUEUE_CAPACITY + 1_usize
    );
    assert!(!ran_on_runtime.load(Ordering::SeqCst));
}

fn vault_environment() -> EnvironmentSnapshot {
    EnvironmentSnapshot {
        values: BTreeMap::from([
            (
                "HCP_VAULT_ADDR".to_owned(),
                "http://vault.test:8200".to_owned(),
            ),
            ("HCP_VAULT_TOKEN".to_owned(), "vault-token".to_owned()),
        ]),
    }
}
