use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::skills::sandbox::sdk::SdkSessions as CoreSdkSessions;
use betterlite_core::skills::sandbox::session::{
    SandboxSession, SdkFailure, SessionError, SessionOpener, SessionOptions,
};
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::host::{HostConfig, PythonHost};
use betterlite_pyhost::optional_library::OptionalLibrary;
use tokio::sync::OnceCell;

pub struct SdkSessions {
    deadline: Duration,
    sessions: OnceCell<CoreSdkSessions>,
}

impl SdkSessions {
    #[must_use]
    pub const fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            sessions: OnceCell::const_new(),
        }
    }
}

#[async_trait]
impl SessionOpener for SdkSessions {
    async fn open(
        &self,
        options: &SessionOptions,
    ) -> Result<Box<dyn SandboxSession>, SessionError> {
        let deadline = self.deadline;
        let sessions = self
            .sessions
            .get_or_try_init(|| ready(start_sdk_sessions(deadline)))
            .await?;
        sessions.open(options).await
    }
}

fn start_sdk_sessions(deadline: Duration) -> Result<CoreSdkSessions, SessionError> {
    let host = PythonHost::start(&HostConfig::default()).map_err(|error| SessionError::Start {
        source: SdkFailure::from(error.to_string()),
    })?;
    Ok(CoreSdkSessions {
        host,
        tracker: Arc::new(WorkTracker::default()),
        library: OptionalLibrary::default(),
        deadline,
    })
}
