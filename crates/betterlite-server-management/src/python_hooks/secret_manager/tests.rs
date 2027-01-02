#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::callable_handle::CallDeadline;
use betterlite_pyhost::json_values::JsonValue;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretManager as _, CustomSecretOperation, CustomValue,
};
use betterlite_secret_managers::custom_loader::{CustomLoaderError, load_custom_secret_manager};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use futures_util::FutureExt as _;
use futures_util::future::join;
use pyo3::types::PyAnyMethods as _;
use secrecy::ExposeSecret as _;
use tempfile::{TempDir, tempdir};
use tokio::sync::oneshot;
use tokio::time::{Instant, advance, resume, timeout, timeout_at};

use super::calls::prepare_async_call;
use super::{
    PythonManagerRuntime, PythonManagerRuntimeError, PythonSecretManager, ensure_runtime,
    load_secret_manager,
};
use crate::python_hooks::deadline::HOOK_DEADLINE;
use crate::python_hooks::test_support;
use crate::python_hooks::{HooksError, PythonHooks};

const BASE_CLASS: &str = r#"class CustomSecretManager:
    def __init__(self, secret_manager_name=None, **kwargs):
        self.secret_manager_name = (
            "custom_secret_manager" if secret_manager_name is None else secret_manager_name
        )
"#;

const NAMED_MANAGER: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    def __init__(self):
        super().__init__(secret_manager_name="oracle_manager")

    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return self.sync_read_secret(secret_name, optional_params)

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        return None
"#;

const IMPORT_ONCE: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

with open(__MARKER__, "a") as marker:
    marker.write("imported\n")

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return None

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        return None
"#;

const STORED_SECRETS: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    VALUES = {"ORACLE_KEY": "sk-oracle"}

    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return self.VALUES.get(secret_name)

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        return self.VALUES.get(secret_name)
"#;

const PARAMS_CHECK: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return self.sync_read_secret(secret_name, optional_params)

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        expected = {
            "custom_secret_manager": "custom_manager.Manager",
            "hosted_keys": ["ORACLE_KEY"],
            "store_virtual_keys": True,
            "nested": {"count": 2, "enabled": False, "none": None, "ratio": 1.5, "tags": ["a"]},
        }
        if not isinstance(optional_params, dict):
            return "not-a-dict"
        if optional_params != expected:
            return "wrong-params"
        return "params-ok"
"#;

const RAISING: &str = r#"
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        raise RuntimeError("async boom")

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        raise ValueError("boom")
"#;

const NON_TEXT: &str = r#"
"""manager that returns a non-string"""
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        return 7

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        return 7
"#;

const SLOW_MANAGER: &str = r#"
import asyncio
import threading
from betterlite.integrations.custom_secret_manager import CustomSecretManager

class Manager(CustomSecretManager):
    def __init__(self):
        super().__init__()
        self.cancelled = threading.Event()

    async def async_read_secret(self, secret_name, optional_params=None, timeout=None):
        if secret_name == "TYPESAFE_API_KEY":
            return "first"
        try:
            await asyncio.Event().wait()
        except asyncio.CancelledError:
            self.cancelled.set()
            raise

    def sync_read_secret(self, secret_name, optional_params=None, timeout=None):
        return None
"#;

const NOT_SUBCLASS: &str = "class Manager:\n    pass\n";

const NOT_A_CLASS: &str = "value = 3\n";

struct Fixture {
    directory: TempDir,
    config_path: PathBuf,
    service: PythonHooks,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.yaml");
        fs::write(&config_path, b"model_list: []\n").unwrap();
        let package = directory.path().join("betterlite").join("integrations");
        fs::create_dir_all(&package).unwrap();
        fs::write(directory.path().join("betterlite/__init__.py"), "").unwrap();
        fs::write(
            directory.path().join("betterlite/integrations/__init__.py"),
            "",
        )
        .unwrap();
        fs::write(package.join("custom_secret_manager.py"), BASE_CLASS).unwrap();
        let service = test_support::service(Some(config_path.clone()));
        Self {
            directory,
            config_path,
            service,
        }
    }

    fn module(&self, name: &str, source: &str) -> String {
        fs::write(self.directory.path().join(format!("{name}.py")), source).unwrap();
        name.to_owned()
    }

    fn marker(&self) -> PathBuf {
        self.directory.path().join("marker.txt")
    }

    fn load_path(&self, class_path: &str) -> Result<PythonSecretManager, HooksError> {
        load_secret_manager(&self.service, Some(&self.config_path), Some(class_path))
    }

    fn load(&self, module: &str, class: &str) -> Result<PythonSecretManager, HooksError> {
        self.load_path(&format!("{module}.{class}"))
    }

    fn load_error_path(&self, class_path: &str) -> HooksError {
        match self.load_path(class_path) {
            Ok(_manager) => panic!("{class_path} must not load"),
            Err(error) => error,
        }
    }

    fn load_error(&self, module: &str, class: &str) -> HooksError {
        self.load_error_path(&format!("{module}.{class}"))
    }
}

fn loader_error(error: &HooksError) -> &CustomLoaderError<PythonManagerRuntimeError> {
    let HooksError::SecretManager { source } = error else {
        panic!("expected a custom secret manager load error, got {error:?}");
    };
    source
}

fn optional_params() -> CustomParams {
    let nested = CustomValue::Object(BTreeMap::from([
        ("count".to_owned(), CustomValue::Integer(2)),
        ("enabled".to_owned(), CustomValue::Bool(false)),
        ("none".to_owned(), CustomValue::Null),
        ("ratio".to_owned(), CustomValue::Number("1.5".to_owned())),
        (
            "tags".to_owned(),
            CustomValue::Array(vec![CustomValue::String("a".to_owned())]),
        ),
    ]));
    BTreeMap::from([
        (
            "custom_secret_manager".to_owned(),
            CustomValue::String("custom_manager.Manager".to_owned()),
        ),
        (
            "hosted_keys".to_owned(),
            CustomValue::Array(vec![CustomValue::String("ORACLE_KEY".to_owned())]),
        ),
        ("nested".to_owned(), nested),
        ("store_virtual_keys".to_owned(), CustomValue::Bool(true)),
    ])
}

#[test]
fn secret_manager_load_answers_the_named_manager() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", NAMED_MANAGER);
    let manager = fixture.load(&module, "Manager").unwrap();
    assert_eq!(manager.secret_manager_name(), "oracle_manager");
    assert_eq!(manager.deadline, HOOK_DEADLINE);
    assert!(!fixture.service.starting.load(Ordering::Acquire));
}

#[tokio::test]
async fn secret_manager_runtime_starting_is_a_named_error() {
    let fixture = Fixture::new();
    fixture.service.starting.store(true, Ordering::Release);
    let ensure_error = match ensure_runtime(&fixture.service) {
        Ok(_runtime) => panic!("a held start claim must not start a second runtime"),
        Err(error) => error,
    };
    assert!(
        matches!(ensure_error, HooksError::RuntimeStarting),
        "got: {ensure_error}"
    );
    let start_error = match fixture.service.start_runtime().await {
        Ok(_runtime) => panic!("a held start claim must not start a second runtime"),
        Err(error) => error,
    };
    assert!(
        matches!(start_error, HooksError::RuntimeStarting),
        "got: {start_error}"
    );
}

#[test]
fn secret_manager_module_body_runs_once() {
    let fixture = Fixture::new();
    let marker = fixture.marker();
    let marker_text = marker.to_str().unwrap();
    let source = IMPORT_ONCE.replace("__MARKER__", &format!("{marker_text:?}"));
    let module = fixture.module("custom_manager", &source);
    fixture.load(&module, "Manager").unwrap();
    assert_eq!(fs::read_to_string(&marker).unwrap(), "imported\n");
}

#[test]
fn secret_manager_sync_read_answers_stored_text() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", STORED_SECRETS);
    let manager = fixture.load(&module, "Manager").unwrap();
    let secret = manager
        .sync_read_secret("ORACLE_KEY", None)
        .unwrap()
        .unwrap();
    assert_eq!(secret.expose_secret(), "sk-oracle");
}

#[test]
fn secret_manager_sync_read_returns_none_for_missing_name() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", STORED_SECRETS);
    let manager = fixture.load(&module, "Manager").unwrap();
    let secret = manager.sync_read_secret("MISSING", None).unwrap();
    assert!(secret.is_none());
}

#[test]
fn secret_manager_sync_read_passes_optional_params() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", PARAMS_CHECK);
    let manager = fixture.load(&module, "Manager").unwrap();
    let params = optional_params();
    let secret = manager
        .sync_read_secret("ORACLE_KEY", Some(&params))
        .unwrap()
        .unwrap();
    assert_eq!(secret.expose_secret(), "params-ok");
}

#[test]
fn secret_manager_sync_read_exception_is_an_operation_failure() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", RAISING);
    let manager = fixture.load(&module, "Manager").unwrap();
    let error = manager.sync_read_secret("ORACLE_KEY", None).unwrap_err();
    let CustomSecretError::Operation(failure) = error else {
        panic!("expected an operation failure");
    };
    assert_eq!(failure.operation, CustomSecretOperation::ReadSynchronously);
    assert_eq!(failure.exception_type, "ValueError");
    assert_eq!(failure.message, "boom");
}

#[test]
fn secret_manager_non_text_return_is_an_operation_failure() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", NON_TEXT);
    let manager = fixture.load(&module, "Manager").unwrap();
    let error = manager.sync_read_secret("ORACLE_KEY", None).unwrap_err();
    let CustomSecretError::Operation(failure) = error else {
        panic!("expected an operation failure");
    };
    assert_eq!(failure.operation, CustomSecretOperation::ReadSynchronously);
    assert_eq!(failure.exception_type, "TypeError");
    assert!(failure.message.contains("returned int"));
}

#[tokio::test]
async fn secret_manager_async_read_answers_same_value() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", STORED_SECRETS);
    let manager = fixture.load(&module, "Manager").unwrap();
    let secret = manager
        .async_read_secret("ORACLE_KEY", None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(secret.expose_secret(), "sk-oracle");
    let missing = manager.async_read_secret("MISSING", None).await.unwrap();
    assert!(missing.is_none());
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn secret_manager_async_read_exception_is_an_operation_failure() {
    let fixture = Fixture::new();
    let module = fixture.module("custom_manager", RAISING);
    let manager = fixture.load(&module, "Manager").unwrap();
    let error = manager
        .async_read_secret("ORACLE_KEY", None)
        .await
        .unwrap_err();
    let CustomSecretError::Operation(failure) = error else {
        panic!("expected an operation failure");
    };
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRead);
    assert_eq!(failure.exception_type, "RuntimeError");
    assert_eq!(failure.message, "async boom");
    fixture.service.shutdown().await;
}

#[tokio::test]
async fn secret_manager_async_read_past_deadline_is_a_host_failure() {
    let fixture = Fixture::new();
    let module = fixture.module("slow_manager", SLOW_MANAGER);
    fixture.load(&module, "Manager").unwrap();
    let hooks = fixture.service.inner.get().unwrap();
    let mut runtime = PythonManagerRuntime::new(
        hooks.host.clone(),
        Arc::clone(&hooks.tracker),
        Duration::from_millis(100),
    );
    let class_path = format!("{module}.Manager");
    let manager =
        load_custom_secret_manager(Some(&fixture.config_path), Some(&class_path), &mut runtime)
            .unwrap();
    assert_eq!(manager.deadline, Duration::from_millis(100));
    let error = manager
        .async_read_secret("ORACLE_KEY", None)
        .await
        .unwrap_err();
    let CustomSecretError::Host { operation, source } = error else {
        panic!("expected a host failure");
    };
    assert_eq!(operation, CustomSecretOperation::AsyncRead);
    assert!(!source.to_string().is_empty());
    fixture.service.shutdown().await;
}

#[test]
fn secret_manager_non_subclass_is_wrong_base() {
    let fixture = Fixture::new();
    let module = fixture.module("wrong_base", NOT_SUBCLASS);
    let error = fixture.load_error(&module, "Manager");
    assert!(
        matches!(
            loader_error(&error),
            CustomLoaderError::WrongBase(name) if name == "Manager"
        ),
        "got: {error}"
    );
}

#[test]
fn secret_manager_non_class_attribute_is_a_load_failure() {
    let fixture = Fixture::new();
    let module = fixture.module("not_a_class", NOT_A_CLASS);
    let error = fixture.load_error(&module, "value");
    assert!(
        matches!(
            loader_error(&error),
            CustomLoaderError::Runtime(PythonManagerRuntimeError::Python(_))
        ),
        "got: {error}"
    );
}

#[test]
fn secret_manager_invalid_class_path_is_refused() {
    let fixture = Fixture::new();
    let error = fixture.load_error_path("a.b.c");
    assert!(
        matches!(loader_error(&error), CustomLoaderError::InvalidClassPath),
        "got: {error}"
    );
}

#[test]
fn secret_manager_missing_file_is_file_not_found() {
    let fixture = Fixture::new();
    let error = fixture.load_error_path("absent.Manager");
    assert!(
        matches!(
            loader_error(&error),
            CustomLoaderError::FileNotFound(path) if path.ends_with("absent.py")
        ),
        "got: {error}"
    );
}

fn live_manager(manager: &Arc<PythonSecretManager>) -> LiveSecrets {
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(Arc::<PythonSecretManager>::clone(manager)),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: Some(Arc::<PythonSecretManager>::clone(manager)),
    }));
    LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn jev_slow_python_base_is_cancelled_on_the_key_deadline() {
    let fixture = Fixture::new();
    let module = fixture.module("slow_base", SLOW_MANAGER);
    let manager = Arc::new(fixture.load(&module, "Manager").unwrap());
    let live = live_manager(&manager);
    let held = live.environment.lock().await;
    let deadline = Instant::now().checked_add(HOOK_DEADLINE).unwrap();
    let mut key = pin!(live.secret_str_until("TYPESAFE_API_KEY", deadline));
    assert!(key.as_mut().now_or_never().is_none());
    advance(Duration::from_secs(29)).await;
    resume();
    drop(held);
    assert!(key.await.unwrap().unwrap().is_some());
    let _elapsed = live
        .secret_str_until("TYPESAFE_API_BASE", deadline)
        .await
        .unwrap_err();
    assert_cancelled(&manager).await;
    timeout(Duration::from_secs(2), fixture.service.shutdown())
        .await
        .unwrap();
    assert_eq!(manager.tracker.stats().running, 0);
}

#[tokio::test(start_paused = true)]
async fn jev_queued_python_wait_uses_the_original_deadline() {
    let fixture = Fixture::new();
    let module = fixture.module("queued_base", SLOW_MANAGER);
    let mut manager = fixture.load(&module, "Manager").unwrap();
    manager.tracker = Arc::new(WorkTracker::new(1, HOOK_DEADLINE));
    let prepared = manager.host.attach(|py| {
        prepare_async_call(py, &manager.object, "TYPESAFE_API_BASE", &JsonValue::Null).unwrap()
    });
    let deadline = Instant::now().checked_add(HOOK_DEADLINE).unwrap();
    let mut call = Box::pin(prepared.invoke(
        &manager.host,
        &manager.tracker,
        CallDeadline::from_now(HOOK_DEADLINE),
    ));
    // The first job owns the permit until its result is polled. Queue a job ahead of the waiter.
    manager
        .host
        .attach(|_py| assert!(call.as_mut().now_or_never().is_none()));
    let busy = occupy_worker(&manager);
    let ((), outcome) = join(busy, timeout_at(deadline, call)).await;
    assert!(!matches!(outcome, Ok(Ok(_))));
    assert_cancelled(&manager).await;
    manager.tracker.shutdown().await;
    fixture.service.shutdown().await;
}

async fn occupy_worker(manager: &PythonSecretManager) {
    let (started, running) = oneshot::channel();
    let (release, blocked) = oneshot::channel();
    let work = manager
        .tracker
        .run(&manager.host, HOOK_DEADLINE, move |py| {
            started.send(()).unwrap();
            py.detach(move || blocked.blocking_recv().unwrap());
        });
    let delay = async {
        running.await.unwrap();
        advance(Duration::from_secs(29)).await;
        resume();
        release.send(()).unwrap();
    };
    let (result, ()) = join(work, delay).await;
    result.unwrap();
}

async fn assert_cancelled(manager: &PythonSecretManager) {
    let object = Arc::clone(&manager.object);
    let cancelled = manager
        .tracker
        .run(&manager.host, Duration::from_secs(3), move |py| {
            object
                .bind(py)
                .getattr("cancelled")?
                .call_method1("wait", (2_u32,))?
                .is_truthy()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled);
}
