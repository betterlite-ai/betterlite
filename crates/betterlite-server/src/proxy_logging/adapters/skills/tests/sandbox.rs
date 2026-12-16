#![allow(
    clippy::too_many_lines,
    reason = "the sandbox scenarios build a stalled host, open sessions and assert the tracked host lifecycle step by step"
)]

use std::ffi::CString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use betterlite_core::api::skills::hook::settings::{HookKwargs, HookSettings};
use betterlite_core::skills::sandbox::programs::SESSION_LANG;
use betterlite_core::skills::sandbox::session::{
    RunResult, SandboxSession, SdkFailure, SessionError, SessionOpener as _, SessionOptions,
};
use betterlite_pyhost::host::{HostConfig, PythonHost};
use betterlite_pyhost::optional_library::LibraryError;
use betterlite_server_base::audit_events::callbacks::{AuditTaskSpawner, TrackerSpawner};
use pyo3::types::{PyAnyMethods as _, PyModule};
use pyo3::{Py, PyAny, Python};
use tokio::runtime::Builder;
use tokio::sync::{Notify, OnceCell};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use super::super::sandbox::{HostInitializer, SdkSessions, library_failure};
use super::super::sandbox_sessions;
use super::support::empty_config;
use crate::routes::tests::state_for;
use crate::state::audit_sink::Slot;

const FAKE_SDK: &str = "
class _Result:
    def __init__(self, exit_code, stdout, stderr):
        self.exit_code = exit_code
        self.stdout = stdout
        self.stderr = stderr
class _Inner:
    def run(self, code):
        return _Result(0, 'out:' + code, None)
class SandboxSession:
    def __init__(self, **kwargs):
        self.kwargs = kwargs
    def __enter__(self):
        return _Inner()
    def __exit__(self, *args):
        return None
";

const STALL_IMPORT_MODULE: &str = "_betterlite_skill_stall";
const STALL_SDK: &str = r#"
import importlib.abc
import sys
import threading
entered = threading.Event()
release = threading.Event()
finished = threading.Event()
class _Finder(importlib.abc.MetaPathFinder):
    def find_spec(self, fullname, path=None, target=None):
        if fullname != "llm_sandbox":
            return None
        entered.set()
        release.wait()
        finished.set()
        raise ModuleNotFoundError("No module named 'llm_sandbox'", name="llm_sandbox")
sys.meta_path.insert(0, _Finder())
sys.modules.pop("llm_sandbox", None)
"#;

struct StalledImport {
    host: PythonHost,
    entered: Py<PyAny>,
    release: Py<PyAny>,
    finished: Py<PyAny>,
}

impl StalledImport {
    fn event_set(&self, event: &Py<PyAny>) -> bool {
        self.host.attach(|py| {
            event
                .bind(py)
                .call_method0("is_set")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        })
    }

    fn release_import(&self) {
        self.host.attach(|py| {
            let _set = self.release.bind(py).call_method0("set").unwrap();
        });
    }
}

impl Drop for StalledImport {
    fn drop(&mut self) {
        self.release_import();
    }
}

fn install_stalled_import(host: &PythonHost) -> StalledImport {
    let (entered, release, finished) = host.attach(|py| {
        let source = CString::new(STALL_SDK).expect("the stalled SDK source has no nul byte");
        let module =
            PyModule::from_code(py, &source, c"stalled_sdk.py", c"_betterlite_skill_stall")
                .expect("the stalled SDK module compiles");
        let events = (
            module.getattr("entered").unwrap().unbind(),
            module.getattr("release").unwrap().unbind(),
            module.getattr("finished").unwrap().unbind(),
        );
        py.import("sys")
            .unwrap()
            .getattr("modules")
            .unwrap()
            .set_item(STALL_IMPORT_MODULE, module)
            .unwrap();
        events
    });
    StalledImport {
        host: host.clone(),
        entered,
        release,
        finished,
    }
}

async fn wait_for_stalled_import_entered(stalled: &StalledImport) {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    loop {
        if stalled.event_set(&stalled.entered) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the stalled import event never fired"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

#[derive(Clone, Copy)]
enum StartOutcome {
    Session,
    SdkMissing,
}

fn initialization_settled(opener: &SdkSessions, expected: StartOutcome) -> bool {
    let slot = opener
        .initialization
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    slot.as_ref().is_some_and(|receiver| {
        let borrowed = receiver.borrow();
        match expected {
            StartOutcome::Session => matches!(&*borrowed, Some(Ok(_))),
            StartOutcome::SdkMissing => matches!(&*borrowed, Some(Err(SessionError::SdkMissing))),
        }
    })
}

async fn wait_for_initialization(opener: &SdkSessions, expected: StartOutcome, failure: &str) {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    while !initialization_settled(opener, expected) {
        assert!(Instant::now() < deadline, "{failure}");
        sleep(Duration::from_millis(5)).await;
    }
}

fn start_host(install_fake: bool) -> Result<PythonHost, SessionError> {
    let host = PythonHost::start(&HostConfig::default()).map_err(|error| SessionError::Start {
        source: SdkFailure::from(error.to_string()),
    })?;
    if install_fake {
        let source = CString::new(FAKE_SDK).map_err(|error| SessionError::Start {
            source: SdkFailure::from(error.to_string()),
        })?;
        host.attach(|py| {
            let module = PyModule::from_code(py, &source, c"llm_sandbox.py", c"llm_sandbox")
                .expect("the fake SDK module compiles");
            py.import("sys")
                .unwrap()
                .getattr("modules")
                .unwrap()
                .set_item("llm_sandbox", module)
                .unwrap();
        });
    }
    Ok(host)
}

fn session_options() -> SessionOptions {
    SessionOptions {
        lang: SESSION_LANG,
        verbose: false,
        image: None,
    }
}

fn sessions(deadline: Duration, initializer: HostInitializer) -> (SdkSessions, TaskTracker) {
    let tasks = TaskTracker::new();
    let opener = sessions_on(&tasks, deadline, initializer);
    (opener, tasks)
}

fn sessions_on(
    tasks: &TaskTracker,
    deadline: Duration,
    initializer: HostInitializer,
) -> SdkSessions {
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: tasks.clone(),
    });
    SdkSessions {
        deadline,
        spawner,
        sessions: OnceCell::const_new(),
        initialization: Mutex::new(None),
        initializer,
    }
}

#[tokio::test]
async fn skills_sandbox_starts_python_once_and_opens_usable_sessions() {
    let launches = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
    let initializer: HostInitializer = Arc::new(move || {
        let _previous = counted.fetch_add(1, Ordering::SeqCst);
        start_host(true)
    });
    let (opener, _tasks) = sessions(Duration::from_secs(5), initializer);
    assert!(Python::try_attach(|_| ()).is_none());
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    let options = session_options();
    let first = opener.open(&options).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert!(Python::try_attach(|_| ()).is_some());
    assert_eq!(
        first.run("print(1)").await.unwrap(),
        RunResult {
            exit_code: 0,
            stdout: Some(String::from("out:print(1)")),
            stderr: None,
        }
    );
    let second = opener.open(&options).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    assert_eq!(
        second.run("print(2)").await.unwrap(),
        RunResult {
            exit_code: 0,
            stdout: Some(String::from("out:print(2)")),
            stderr: None,
        }
    );
    first.close().await.unwrap();
    second.close().await.unwrap();
}

#[tokio::test]
async fn skills_sandbox_reports_a_missing_sdk() {
    let initializer: HostInitializer = Arc::new(|| {
        let host = start_host(false)?;
        host.attach(|py| {
            py.import("sys")
                .unwrap()
                .getattr("modules")
                .unwrap()
                .set_item("llm_sandbox", py.None())
                .unwrap();
        });
        Ok(host)
    });
    let (opener, _tasks) = sessions(Duration::from_secs(5), initializer);
    let Err(error) = opener.open(&session_options()).await else {
        panic!("the sandbox opened without the SDK");
    };
    assert_eq!(error, SessionError::SdkMissing);
}

#[tokio::test]
async fn skills_sandbox_propagates_host_start_failure() {
    let initializer: HostInitializer = Arc::new(|| {
        Err(SessionError::Start {
            source: SdkFailure::from(String::from("interpreter failed")),
        })
    });
    let (opener, _tasks) = sessions(Duration::from_secs(5), initializer);
    let Err(error) = opener.open(&session_options()).await else {
        panic!("the sandbox opened after a failed host start");
    };
    assert_eq!(
        error,
        SessionError::Start {
            source: SdkFailure::from(String::from("interpreter failed")),
        }
    );
}

#[tokio::test]
async fn skills_sandbox_reports_a_panicking_host_start() {
    let initializer: HostInitializer = Arc::new(|| -> Result<PythonHost, SessionError> {
        panic!("the test initializer panicked");
    });
    let (opener, _tasks) = sessions(Duration::from_secs(5), initializer);
    let Err(error) = opener.open(&session_options()).await else {
        panic!("the sandbox opened after a panicking host start");
    };
    assert!(matches!(
        error,
        SessionError::Start { source } if source.message.contains("the Python host task failed")
    ));
}

#[tokio::test]
async fn skills_sandbox_times_out_a_stalled_host_start() {
    let gate = StartGateGuard {
        gate: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate.gate, &entered, &launches, false);
    let (opener, tasks) = sessions(Duration::from_millis(50), initializer);
    let result = opener.open(&session_options()).await;
    release_start_gate(&gate.gate);
    let Err(error) = result else {
        panic!("the sandbox opened after a stalled host start");
    };
    assert!(matches!(
        error,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
    wait_for_tasks(&tasks).await;
}

type StartGate = Arc<(Mutex<bool>, Condvar)>;

struct StartGateGuard {
    gate: StartGate,
}

impl Drop for StartGateGuard {
    fn drop(&mut self) {
        release_start_gate(&self.gate);
    }
}

fn stalled_initializer(
    gate: &StartGate,
    entered: &Arc<Notify>,
    launches: &Arc<AtomicUsize>,
    succeed: bool,
) -> HostInitializer {
    let waiting = Arc::clone(gate);
    let signal = Arc::clone(entered);
    let counted = Arc::clone(launches);
    Arc::new(move || {
        let _previous = counted.fetch_add(1, Ordering::SeqCst);
        signal.notify_one();
        wait_for_start_gate(&waiting);
        if succeed {
            start_host(true)
        } else {
            Err(SessionError::Start {
                source: SdkFailure::from(String::from("released")),
            })
        }
    })
}

fn wait_for_start_gate(gate: &StartGate) {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    let (lock, wake) = gate.as_ref();
    let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while !*released {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, _waited) = wake
            .wait_timeout(released, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        released = guard;
    }
    // significant_drop_tightening cannot see that the loop needs the guard
    drop(released);
}

fn release_start_gate(gate: &StartGate) {
    let (lock, wake) = gate.as_ref();
    *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
    wake.notify_all();
}

async fn wait_for_tasks(tasks: &TaskTracker) {
    tasks.close();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
}

async fn assert_run(session: &dyn SandboxSession, code: &str, output: &str) {
    assert_eq!(
        session.run(code).await.unwrap(),
        RunResult {
            exit_code: 0,
            stdout: Some(String::from(output)),
            stderr: None,
        }
    );
}

#[tokio::test]
async fn skills_sandbox_retries_after_a_failed_start() {
    let launches = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
    let initializer: HostInitializer = Arc::new(move || {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(SessionError::Start {
                source: SdkFailure::from(String::from("interpreter failed")),
            });
        }
        start_host(true)
    });
    let (opener, tasks) = sessions(Duration::from_secs(5), initializer);
    let options = session_options();
    let Err(error) = opener.open(&options).await else {
        panic!("the sandbox opened after a failed host start");
    };
    assert_eq!(
        error,
        SessionError::Start {
            source: SdkFailure::from(String::from("interpreter failed")),
        }
    );
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
    let session = opener.open(&options).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 2_usize);
    assert_eq!(
        session.run("print(1)").await.unwrap(),
        RunResult {
            exit_code: 0,
            stdout: Some(String::from("out:print(1)")),
            stderr: None,
        }
    );
    session.close().await.unwrap();
    wait_for_tasks(&tasks).await;
}

#[tokio::test]
async fn skills_sandbox_prevents_duplicate_initializers_after_timeout() {
    let gate = StartGateGuard {
        gate: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate.gate, &entered, &launches, false);
    let (opener, tasks) = sessions(Duration::from_millis(50), initializer);
    let options = session_options();
    let Err(first) = opener.open(&options).await else {
        panic!("the sandbox opened after a stalled host start");
    };
    assert!(matches!(
        first,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
    let Err(second) = opener.open(&options).await else {
        panic!("the sandbox opened while the host start was still stalled");
    };
    assert!(matches!(
        second,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
    release_start_gate(&gate.gate);
    wait_for_tasks(&tasks).await;
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn skills_sandbox_retains_in_flight_start_across_caller_cancellation() {
    let gate = StartGateGuard {
        gate: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate.gate, &entered, &launches, true);
    let (opener, _tasks) = sessions(Duration::from_secs(5), initializer);
    let options = session_options();
    let Err(_first_elapsed) = timeout(Duration::from_millis(50), opener.open(&options)).await
    else {
        panic!("the sandbox opened before the stalled host start was released");
    };
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let Err(_second_elapsed) = timeout(Duration::from_millis(50), opener.open(&options)).await
    else {
        panic!("the sandbox opened while the host start was still stalled");
    };
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
    release_start_gate(&gate.gate);
    timeout(
        Duration::from_secs(5),
        wait_for_initialization(
            &opener,
            StartOutcome::Session,
            "the Python host start did not finish",
        ),
    )
    .await
    .unwrap();
    let session = opener.open(&options).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
    assert_run(session.as_ref(), "print(1)", "out:print(1)").await;
    session.close().await.unwrap();
}

#[tokio::test]
async fn skills_sandbox_initialization_is_drained_by_server_tracker() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let _parts = Slot::parts_with_tracker(&state, &tasks);
    let gate = StartGateGuard {
        gate: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate.gate, &entered, &launches, true);
    let settings = HookSettings::from(HookKwargs::default());
    let opener = sandbox_sessions(&state, &settings, initializer);
    let options = session_options();
    let Err(_opening) = timeout(Duration::from_millis(50), opener.open(&options)).await else {
        panic!("the sandbox opened before the stalled host start was released");
    };
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    tasks.close();
    let _elapsed = timeout(Duration::from_millis(50), tasks.wait())
        .await
        .expect_err("the server tracker must wait for an in-flight host start");
    release_start_gate(&gate.gate);
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn skills_sandbox_bounds_a_stalled_sdk_import_at_the_deadline() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let _parts = Slot::parts_with_tracker(&state, &tasks);
    let host = start_host(false).unwrap();
    let stalled = install_stalled_import(&host);
    let initializer_host = host.clone();
    let initializer: HostInitializer = Arc::new(move || Ok(initializer_host.clone()));
    let settings = HookSettings::from(HookKwargs {
        max_iterations: None,
        sandbox_timeout: Some(Duration::from_millis(50)),
    });
    let opener = sandbox_sessions(&state, &settings, initializer);
    let Err(error) = opener.open(&session_options()).await else {
        panic!("the sandbox opened while the SDK import was stalled");
    };
    assert!(matches!(
        error,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
    wait_for_stalled_import_entered(&stalled).await;
    tasks.close();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
    assert!(!stalled.event_set(&stalled.finished));
    stalled.release_import();
    wait_for_initialization(
        &opener,
        StartOutcome::SdkMissing,
        "the stalled SDK import did not settle after release",
    )
    .await;
    assert!(stalled.event_set(&stalled.finished));
}

#[test]
fn skills_sandbox_shuts_down_owned_runtime_while_the_sdk_import_is_blocked() {
    let host = start_host(false).unwrap();
    let stalled = install_stalled_import(&host);
    let initializer_host = host.clone();
    let initializer: HostInitializer = Arc::new(move || Ok(initializer_host.clone()));
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let tasks = TaskTracker::new();
    let opener = sessions_on(&tasks, Duration::from_millis(50), initializer);
    let options = session_options();
    let result = runtime.block_on(opener.open(&options));
    let Err(error) = result else {
        panic!("the sandbox opened while the SDK import was stalled");
    };
    assert!(matches!(
        error,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
    runtime.block_on(wait_for_stalled_import_entered(&stalled));
    assert!(!stalled.event_set(&stalled.finished));
    let started = Instant::now();
    drop(runtime);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "dropping the owned runtime waited for the stalled SDK import"
    );
    assert!(!stalled.event_set(&stalled.finished));
    finish_stalled_runtime(&opener, &stalled, &tasks);
}

fn finish_stalled_runtime(opener: &SdkSessions, stalled: &StalledImport, tasks: &TaskTracker) {
    tasks.close();
    stalled.release_import();
    let checker = Builder::new_current_thread().enable_all().build().unwrap();
    checker.block_on(wait_for_initialization(
        opener,
        StartOutcome::SdkMissing,
        "the stalled SDK import did not settle after release",
    ));
    assert!(stalled.event_set(&stalled.finished));
}

#[test]
fn skills_sandbox_maps_sdk_import_failures() {
    let missing = LibraryError::NotInstalled {
        module: String::from("llm_sandbox"),
        install_hint: String::from("llm-sandbox"),
    };
    assert_eq!(library_failure(&missing), SessionError::SdkMissing);
    let broken = LibraryError::NotCallable {
        module: String::from("llm_sandbox"),
        path: String::from("SandboxSession"),
    };
    assert!(matches!(
        library_failure(&broken),
        SessionError::Start { source } if source.message.contains("is not callable")
    ));
}
