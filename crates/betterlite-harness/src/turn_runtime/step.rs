use std::future::{Future as _, poll_fn};
use std::task::Poll;

use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use tokio::time::{Instant, timeout_at};

use crate::errors::HarnessError;
use crate::events::Event;
use crate::types::Harness;

use super::TurnStart;
use super::approval::ApprovalTasks;
use super::control::TurnControl;
use super::result::EndReason;
use super::state::{Flow, TurnState};

pub(super) enum Step {
    Record(Event),
    Finished,
    Cancelled,
    TimedOut,
    RuntimeError(String),
    Propagate(HarnessError),
}

pub(super) enum Next {
    Event(Event),
    Finish(Option<EndReason>),
    Propagated(HarnessError),
}

impl Step {
    pub(super) fn into_next(self, state: &mut TurnState, max_turns: Option<u32>) -> Next {
        match self {
            Self::Record(event) => match state.record(event, max_turns) {
                Flow::Yield(yielded) => Next::Event(yielded),
                Flow::Stop(reason) => Next::Finish(Some(reason)),
            },
            Self::Finished => Next::Finish(None),
            Self::Cancelled => Next::Finish(Some(EndReason::Cancelled)),
            Self::TimedOut => Next::Finish(Some(EndReason::Timeout)),
            Self::RuntimeError(text) => Next::Finish(Some(EndReason::RuntimeError(text))),
            Self::Propagate(error) => Next::Propagated(error),
        }
    }
}

pub(super) async fn next_step(
    events: &mut BoxStream<'_, Result<Event, HarnessError>>,
    start: &TurnStart,
    control: &TurnControl,
    approvals: &mut ApprovalTasks,
) -> Step {
    loop {
        if start
            .deadline
            .is_some_and(|instant| Instant::now() >= instant)
        {
            return Step::TimedOut;
        }
        if let Some(step) = wait_step(events, start, control, approvals).await {
            return step;
        }
    }
}

// tokio::select!'s expansion uses %, which integer_division_remainder_used denies, so the three waits are polled in the same biased order here
async fn wait_step(
    events: &mut BoxStream<'_, Result<Event, HarnessError>>,
    start: &TurnStart,
    control: &TurnControl,
    approvals: &mut ApprovalTasks,
) -> Option<Step> {
    let mut notified = Box::pin(control.notify.notified());
    let mut item = Box::pin(next_item(events, start.deadline, start.harness));
    let mut joined = None;
    let step = poll_fn(|cx| {
        if notified.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Step::Cancelled));
        }
        if let Poll::Ready(item_step) = item.as_mut().poll(cx) {
            return Poll::Ready(item_step);
        }
        if approvals.tasks.is_empty() {
            return Poll::Pending;
        }
        match approvals.tasks.poll_join_next_with_id(cx) {
            Poll::Ready(result) => {
                joined = Some(result);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    })
    .await;
    match joined {
        Some(Some(outcome)) => {
            approvals.settle(outcome);
            None
        }
        Some(None) => None,
        None => step,
    }
}

async fn next_item(
    events: &mut BoxStream<'_, Result<Event, HarnessError>>,
    deadline: Option<Instant>,
    harness: Harness,
) -> Option<Step> {
    let Some(instant) = deadline else {
        return match events.next().await {
            Some(Ok(event)) => recorded(event),
            Some(Err(error)) => Some(failed(error, harness)),
            None => Some(Step::Finished),
        };
    };
    match timeout_at(instant, events.next()).await {
        Err(_elapsed) => Some(Step::TimedOut),
        Ok(None) => Some(Step::Finished),
        Ok(Some(Ok(event))) => recorded(event),
        Ok(Some(Err(error))) => Some(failed(error, harness)),
    }
}

fn recorded(event: Event) -> Option<Step> {
    if matches!(event, Event::Done { .. }) {
        return None;
    }
    Some(Step::Record(event))
}

fn failed(error: HarnessError, harness: Harness) -> Step {
    let propagated = matches!(
        &error,
        HarnessError::InstallFailed(_) | HarnessError::CapabilityUnsupported { .. }
    );
    if propagated {
        return Step::Propagate(error);
    }
    let text = format!("HarnessError: {error}");
    tracing::warn!(harness = harness.name(), error = %text, "harness runtime error");
    Step::RuntimeError(text)
}
