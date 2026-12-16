use std::ffi::CString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use betterlite_core::skills::sandbox::programs::SESSION_LANG;
use betterlite_core::skills::sandbox::session::{
    RunResult, SandboxSession, SdkFailure, SessionError, SessionOpener as _, SessionOptions,
};
use betterlite_pyhost::host::{HostConfig, PythonHost};
use betterlite_pyhost::optional_library::LibraryError;
use pyo3::Python;
use pyo3::types::{PyAnyMethods as _, PyModule};
use tokio::sync::{Notify, OnceCell};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::task::TaskTracker;

use super::super::sandbox::{HostInitializer, SdkSessions, library_failure};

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

fn sessions(deadline: Duration, initializer: HostInitializer) -> SdkSessions {
    SdkSessions {
        deadline,
        tasks: TaskTracker::new(),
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
    let opener = sessions(Duration::from_secs(5), initializer);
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
    let opener = sessions(Duration::from_secs(5), initializer);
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
    let opener = sessions(Duration::from_secs(5), initializer);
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
    let opener = sessions(Duration::from_secs(5), initializer);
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
    opener.tasks.close();
    timeout(Duration::from_secs(5), opener.tasks.wait())
        .await
        .unwrap();
}

#[tokio::test]
async fn skills_sandbox_reports_a_panicking_host_start() {
    let initializer: HostInitializer = Arc::new(|| -> Result<PythonHost, SessionError> {
        panic!("the test initializer panicked");
    });
    let opener = sessions(Duration::from_secs(5), initializer);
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
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let waiting = Arc::clone(&gate);
    let initializer: HostInitializer = Arc::new(move || {
        let (lock, signal) = &*waiting;
        let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*released {
            released = signal
                .wait(released)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(released);
        Err(SessionError::Start {
            source: SdkFailure::from(String::from("released")),
        })
    });
    let opener = sessions(Duration::from_millis(50), initializer);
    let result = opener.open(&session_options()).await;
    let (lock, signal) = &*gate;
    *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
    signal.notify_all();
    let Err(error) = result else {
        panic!("the sandbox opened after a stalled host start");
    };
    assert!(matches!(
        error,
        SessionError::Start { source } if source.message.contains("did not start within")
    ));
}

type StartGate = Arc<(Mutex<bool>, Condvar)>;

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
        let (lock, wake) = &*waiting;
        let mut released = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*released {
            released = wake.wait(released).unwrap_or_else(PoisonError::into_inner);
        }
        drop(released);
        if succeed {
            start_host(true)
        } else {
            Err(SessionError::Start {
                source: SdkFailure::from(String::from("released")),
            })
        }
    })
}

fn release_gate(gate: &StartGate) {
    let (lock, wake) = gate.as_ref();
    *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
    wake.notify_all();
}

async fn wait_for_tasks(opener: &SdkSessions) {
    opener.tasks.close();
    timeout(Duration::from_secs(5), opener.tasks.wait())
        .await
        .unwrap();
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
async fn skills_sandbox_prevents_duplicate_initializers_after_timeout() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate, &entered, &launches, false);
    let opener = sessions(Duration::from_millis(50), initializer);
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
    release_gate(&gate);
    wait_for_tasks(&opener).await;
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
}

async fn wait_for_initialized(opener: &SdkSessions) {
    let deadline = Instant::now().checked_add(Duration::from_secs(5)).unwrap();
    loop {
        let done = {
            let slot = opener
                .initialization
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            slot.as_ref()
                .is_some_and(|receiver| matches!(&*receiver.borrow(), Some(Ok(_))))
        };
        if done {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the Python host start did not finish"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn skills_sandbox_retains_in_flight_start_across_caller_cancellation() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let entered = Arc::new(Notify::new());
    let launches = Arc::new(AtomicUsize::new(0));
    let initializer = stalled_initializer(&gate, &entered, &launches, true);
    let opener = sessions(Duration::from_secs(5), initializer);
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
    release_gate(&gate);
    timeout(Duration::from_secs(5), wait_for_initialized(&opener))
        .await
        .unwrap();
    let session = opener.open(&options).await.unwrap();
    assert_eq!(launches.load(Ordering::SeqCst), 1_usize);
    assert_run(session.as_ref(), "print(1)", "out:print(1)").await;
    session.close().await.unwrap();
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
