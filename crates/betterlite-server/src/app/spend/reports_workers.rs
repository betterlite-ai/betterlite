use std::array;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use chrono::DateTime;
use futures_util::FutureExt as _;
use futures_util::future::join_all;
use secrecy::SecretString;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, resume, timeout};
use tokio_util::task::TaskTracker;

use super::secret_fixtures::{PromptSource, install_vault};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::app::spend::policy::event_policy;
use crate::routes::tests::{empty_config, state_for};
use crate::spend::callbacks::ports::EventPolicy;
use crate::state::shared::Shared;

pub(super) const WORKER_WAIT: Duration = Duration::from_secs(6);

pub(super) struct WaitingVault {
    name: &'static str,
    pub(super) started: Notify,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl ManagerSecretReader for WaitingVault {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            assert_eq!(secret_name, self.name);
            self.started.notify_one();
            let gate = self.release.lock().unwrap().take();
            if let Some(receiver) = gate {
                let _released = receiver.await;
            }
            Some(SecretString::from("true"))
        })
    }
}

pub(super) fn waiting_vault(
    shared: &Shared,
    name: &'static str,
) -> (Arc<WaitingVault>, oneshot::Sender<()>) {
    let (release, receiver) = oneshot::channel();
    let reader = Arc::new(WaitingVault {
        name,
        started: Notify::new(),
        release: Mutex::new(Some(receiver)),
    });
    install_vault(shared, Arc::<WaitingVault>::clone(&reader));
    (reader, release)
}

struct PolicyProbe {
    policy: Arc<dyn EventPolicy>,
    observed: mpsc::Sender<bool>,
}

#[async_trait]
impl CallbackLogger for PolicyProbe {
    fn callback_name(&self) -> &'static str {
        "spend_policy_probe"
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let (policy, _) = self.policy.snapshot().await;
        self.observed.try_send(policy.store_bodies).unwrap();
        Ok(())
    }
}

pub(super) async fn dispatch_prompt() -> bool {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let (observed, mut results) = mpsc::channel(1);
    let probe = Arc::new(PolicyProbe {
        policy: event_policy(&state, &tasks),
        observed,
    });
    record_successes(&state, &probe);
    let exit = SuccessExit::for_server(&state).unwrap();
    PromptSource::Managed.change(&state.shared, true).await;
    let call = logging(0.0);
    let answered = DateTime::parse_from_rfc3339("2026-01-01T00:00:02Z").unwrap();
    let body = br#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
    exit.log_full_reply(&call.state, chat_reply(body, answered).unwrap());
    state.shared.shutdown.start_shutdown();
    exit.tracker.close();
    if timeout(Duration::from_secs(8), exit.tracker.wait())
        .await
        .is_err()
    {
        return false;
    }
    tasks.close();
    tasks.wait().await;
    results.try_recv().unwrap()
}

pub(super) async fn exhaust<Read, F, Output>(
    shared: &Shared,
    name: &'static str,
    tasks: &TaskTracker,
    read: Read,
) -> Vec<Output>
where
    Read: Fn() -> F,
    F: Future<Output = Output>,
{
    let (reader, release) = waiting_vault(shared, name);
    let reads = array::from_fn::<_, 4, _>(|_| read());
    let first = Instant::now();
    let mut results = timeout(WORKER_WAIT, join_all(reads)).await.unwrap();
    assert!(first.elapsed() >= Duration::from_secs(5));
    assert_eq!(tasks.len(), 4);
    let next = Instant::now();
    results.push(timeout(WORKER_WAIT, read()).await.unwrap());
    assert!(next.elapsed() >= Duration::from_secs(5));
    assert_eq!(tasks.len(), 4);
    tasks.close();
    assert!(tasks.wait().now_or_never().is_none());
    resume();
    timeout(WORKER_WAIT, reader.started.notified())
        .await
        .unwrap();
    release.send(()).unwrap();
    timeout(WORKER_WAIT, tasks.wait()).await.unwrap();
    tasks.reopen();
    results
}
