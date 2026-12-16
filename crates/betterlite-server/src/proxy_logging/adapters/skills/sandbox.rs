use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::skills::sandbox::sdk::SdkSessions as CoreSdkSessions;
use betterlite_core::skills::sandbox::session::{
    SandboxSession, SdkFailure, SessionError, SessionOpener, SessionOptions,
};
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::host::PythonHost;
use betterlite_pyhost::optional_library::{LibraryError, OptionalLibrary};
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tokio::time::timeout;

const SDK_MODULE: &str = "llm_sandbox";
const SDK_INSTALL_HINT: &str = "llm-sandbox";

pub(super) type HostInitializer = Arc<dyn Fn() -> Result<PythonHost, SessionError> + Send + Sync>;

pub struct SdkSessions {
    pub(super) deadline: Duration,
    pub(super) sessions: OnceCell<CoreSdkSessions>,
    pub(super) initializer: HostInitializer,
}

#[async_trait]
impl SessionOpener for SdkSessions {
    async fn open(
        &self,
        options: &SessionOptions,
    ) -> Result<Box<dyn SandboxSession>, SessionError> {
        let deadline = self.deadline;
        let initializer = Arc::clone(&self.initializer);
        let sessions = self
            .sessions
            .get_or_try_init(move || start_sdk_sessions(deadline, initializer))
            .await?;
        sessions.open(options).await
    }
}

async fn start_sdk_sessions(
    deadline: Duration,
    initializer: HostInitializer,
) -> Result<CoreSdkSessions, SessionError> {
    let mut workers = JoinSet::new();
    workers.spawn_blocking(move || initialize_host(&initializer));
    let joined = timeout(deadline, workers.join_next())
        .await
        .map_err(|_elapsed| {
            start_failure(format!("the Python host did not start within {deadline:?}"))
        })?;
    match joined {
        Some(Ok(Ok((host, library)))) => Ok(CoreSdkSessions {
            host,
            tracker: Arc::new(WorkTracker::default()),
            library,
            deadline,
        }),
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
