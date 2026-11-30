use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures_core::Stream;
use futures_util::StreamExt as _;
use tokio::sync::{mpsc, oneshot};

use crate::events::Event;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::session::store_session;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;

type Item = Result<Event, SessionRuntimeError>;

pub(super) struct TurnDrive<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    pub(super) session: Box<AsyncSession<S, H, E>>,
    pub(super) prompt: String,
    pub(super) control: TurnControl,
    pub(super) close_after: bool,
    pub(super) sender: mpsc::Sender<Item>,
    pub(super) pull_requests: mpsc::Receiver<()>,
    pub(super) slot: Arc<Mutex<Option<Box<AsyncSession<S, H, E>>>>>,
    pub(super) finished: oneshot::Sender<()>,
}

pub(super) async fn drive_turn<S, H, E>(drive: TurnDrive<S, H, E>)
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    let TurnDrive {
        mut session,
        prompt,
        control,
        close_after,
        sender,
        pull_requests,
        slot,
        finished,
    } = drive;
    let mut turn = Box::pin(session.turn_events(prompt, control, true));
    let held = forward(&mut turn, &sender, pull_requests, close_after).await;
    drop(turn);
    if close_after {
        session.close().await;
        send_all(&sender, held).await;
    } else {
        store_session(&slot, session);
    }
    drop(finished.send(()));
}

// a pull per item: the turn resumes only once the reader asked for the next event, as LiteLLM hands off one event at a time
async fn forward<Source>(
    turn: &mut Pin<Box<Source>>,
    sender: &mpsc::Sender<Item>,
    mut pull_requests: mpsc::Receiver<()>,
    hold_after_terminal: bool,
) -> Vec<Item>
where
    Source: Stream<Item = Item> + Send,
{
    let mut held = Vec::new();
    loop {
        if held.is_empty() && pull_requests.recv().await.is_none() {
            return held;
        }
        let Some(item) = turn.next().await else {
            return held;
        };
        let failed = item.is_err();
        let terminal = failed || matches!(item, Ok(Event::Done { .. }));
        let holding = !held.is_empty() || (hold_after_terminal && terminal);
        let stopped = if holding {
            held.push(item);
            false
        } else {
            sender.send(item).await.is_err()
        };
        if stopped {
            return held;
        }
        if failed {
            return held;
        }
    }
}

async fn send_all(sender: &mpsc::Sender<Item>, held: Vec<Item>) {
    for item in held {
        if sender.send(item).await.is_err() {
            return;
        }
    }
}
