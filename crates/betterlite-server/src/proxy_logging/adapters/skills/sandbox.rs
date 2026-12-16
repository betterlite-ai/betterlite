use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::skills::sandbox::sdk::SdkSessions as CoreSdkSessions;
use betterlite_core::skills::sandbox::session::{
    SandboxSession, SdkFailure, SessionError, SessionOpener, SessionOptions,
};
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::optional_library::{LibraryError, OptionalLibrary};
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

const SDK_MODULE: &str = "llm_sandbox";
const SDK_INSTALL_HINT: &str = "llm-sandbox";

pub(super) type HostInitializer = Arc<dyn Fn() -> Result<PythonHost, SessionError> + Send + Sync>;

pub(super) type SessionResult = Result<Arc<CoreSdkSessions>, SessionError>;

pub(super) type InitializationReceiver = watch::Receiver<Option<SessionResult>>;

pub struct SdkSessions {
    pub(super) deadline: Duration,
    pub(super) spawner: Arc<dyn AuditTaskSpawner>,
    pub(super) sessions: OnceCell<Arc<CoreSdkSessions>>,
    pub(super) initialization: Mutex<Option<InitializationReceiver>>,
    pub(super) initializer: HostInitializer,
}

#[async_trait]
impl SessionOpener for SdkSessions {
    async fn open(
        &self,
        options: &SessionOptions,
    ) -> Result<Box<dyn SandboxSession>, SessionError> {
        let sessions = self.acquire_sessions().await?;
        sessions.open(options).await
    }
}

impl SdkSessions {
    async fn acquire_sessions(&self) -> Result<Arc<CoreSdkSessions>, SessionError> {
        if let Some(sessions) = self.sessions.get() {
            return Ok(Arc::clone(sessions));
        }
        let receiver = self.startup_receiver();
        let deadline = self.deadline;
        let result = timeout(deadline, wait_for_attempt(receiver))
            .await
            .map_err(|_elapsed| {
                start_failure(format!("the Python host did not start within {deadline:?}"))
            })?;
        if let Ok(sessions) = &result {
            let _previous = self.sessions.set(Arc::clone(sessions));
        }
        result
    }

    fn startup_receiver(&self) -> InitializationReceiver {
        let mut slot = self
            .initialization
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = slot.as_ref() {
            let phase = existing.borrow().clone();
            match phase {
                None => return existing.clone(),
                Some(Ok(sessions)) => {
                    let _previous = self.sessions.set(Arc::clone(&sessions));
                    return existing.clone();
                }
                Some(Err(_)) => {}
            }
        }
        let (sender, receiver) = watch::channel(None);
        let initializer = Arc::clone(&self.initializer);
        let deadline = self.deadline;
        let spawner = Arc::clone(&self.spawner);
        let task: AuditCallbackFuture = Box::pin(async move {
            let outcome = start_sdk_sessions(initializer, deadline).await;
            drop(sender.send(Some(outcome)));
        });
        spawner.spawn(task);
        *slot = Some(receiver.clone());
        drop(slot);
        receiver
    }
}

async fn wait_for_attempt(mut receiver: watch::Receiver<Option<SessionResult>>) -> SessionResult {
    loop {
        let phase = receiver.borrow_and_update().clone();
        match phase {
            None => {
                if receiver.changed().await.is_err() {
                    return Err(start_failure(String::from(
                        "the Python host task ended without a result",
                    )));
                }
            }
            Some(result) => return result,
        }
    }
}

async fn start_sdk_sessions(initializer: HostInitializer, deadline: Duration) -> SessionResult {
    let mut blocking = JoinSet::new();
    blocking.spawn_blocking(move || initialize_host(&initializer));
    match blocking.join_next().await {
        Some(Ok(Ok((host, library)))) => Ok(Arc::new(CoreSdkSessions {
            host,
            tracker: Arc::new(WorkTracker::default()),
            library,
            deadline,
        })),
        Some(Ok(Err(error))) => Err(error),
        Some(Err(error)) => Err(start_failure(format!(
            "the Python host task failed: {error}"
        ))),
        None => Err(start_failure(String::from(
            "the Python host task ended without a result",
        ))),
    }
}

fn initialize_host(
    initializer: &HostInitializer,
) -> Result<(PythonHost, OptionalLibrary), SessionError> {
    let host = initializer()?;
    let library = OptionalLibrary::default();
    library
        .import(&host, SDK_MODULE, SDK_INSTALL_HINT)
        .map_err(|error| library_failure(&error))?;
    Ok((host, library))
}

pub(super) fn library_failure(error: &LibraryError) -> SessionError {
    if let LibraryError::NotInstalled { .. } = error {
        return SessionError::SdkMissing;
    }
    start_failure(error.to_string())
}

const fn start_failure(message: String) -> SessionError {
    SessionError::Start {
        source: SdkFailure { message },
    }
}
