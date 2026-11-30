use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use crate::events::{Event, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::driver::{TurnDrive, drive_turn};
use crate::sync_bridge::error::SyncBridgeError;
use crate::sync_bridge::runtime::{SyncRuntime, ensure_sync_context};
use crate::sync_bridge::session::SessionSlot;
use crate::turn_runtime::control::TurnControl;

pub struct SyncEventStream {
    runtime: Arc<SyncRuntime>,
    receiver: Option<mpsc::Receiver<Result<Event, SessionRuntimeError>>>,
    pull_requests: Option<mpsc::Sender<()>>,
    finished: Option<oneshot::Receiver<()>>,
    control: TurnControl,
    result: Option<RunResult>,
    done: bool,
}

impl SyncEventStream {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub const fn result(&self) -> Option<&RunResult> {
        self.result.as_ref()
    }

    // ast-grep-ignore: no-one-line-functions
    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub fn close(&mut self) -> Result<(), SyncBridgeError> {
        if self.done {
            return Ok(());
        }
        ensure_sync_context("stream")?;
        self.done = true;
        self.receiver = None;
        self.pull_requests = None;
        let Some(finished) = self.finished.take() else {
            return Ok(());
        };
        let outcome = self.runtime.run("stream", finished)?;
        match outcome {
            Ok(()) => Ok(()),
            Err(_dropped) => Err(SyncBridgeError::LoopLost),
        }
    }

    // one pull per next() keeps LiteLLM's one-event handoff: the turn resumes only after the reader moved on
    fn pull(&mut self) -> Option<Result<Event, SyncBridgeError>> {
        let Some(pull_requests) = self.pull_requests.as_ref() else {
            self.done = true;
            return None;
        };
        // a failed send means the driver stopped forwarding; the items it queued before closing are still read below
        let _pulled = pull_requests.try_send(());
        let Some(receiver) = self.receiver.take() else {
            self.done = true;
            return None;
        };
        let outcome = self.runtime.run("stream", async move {
            let mut held = receiver;
            let incoming = held.recv().await;
            (held, incoming)
        });
        match outcome {
            Ok((held, Some(Ok(event)))) => {
                self.receiver = Some(held);
                Some(Ok(event))
            }
            Ok((held, Some(Err(error)))) => {
                self.receiver = Some(held);
                Some(Err(SyncBridgeError::Session(error)))
            }
            Ok((held, None)) => {
                self.receiver = Some(held);
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl Iterator for SyncEventStream {
    type Item = Result<Event, SyncBridgeError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if let Err(error) = ensure_sync_context("stream") {
            return Some(Err(error));
        }
        let item = self.pull()?;
        match item {
            Ok(event) => {
                if let Event::Done { result } = &event {
                    self.result = Some(result.clone());
                }
                Some(Ok(event))
            }
            Err(error) => Some(Err(error)),
        }
    }
}

pub(super) fn start_stream<S, H, E>(
    runtime: &Arc<SyncRuntime>,
    session: Box<AsyncSession<S, H, E>>,
    prompt: String,
    close_after: bool,
    slot: SessionSlot<AsyncSession<S, H, E>>,
) -> SyncEventStream
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    let control = TurnControl::default();
    let (sender, receiver) = mpsc::channel(1);
    let (pull_sender, pull_receiver) = mpsc::channel(1);
    let (finished_sender, finished) = oneshot::channel();
    runtime.spawn(drive_turn(TurnDrive {
        session,
        prompt,
        control: control.clone(),
        close_after,
        sender,
        pull_requests: pull_receiver,
        slot,
        finished: finished_sender,
    }));
    SyncEventStream {
        runtime: Arc::clone(runtime),
        receiver: Some(receiver),
        pull_requests: Some(pull_sender),
        finished: Some(finished),
        control,
        result: None,
        done: false,
    }
}
