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
                Flow::Yield(event) => Next::Event(event),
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
        let maybe_step = tokio::select! {
            biased;
            () = control.notify.notified() => Some(Step::Cancelled),
            item = next_item(events, start.deadline, start.harness) => item,
            Some(joined) = approvals.tasks.join_next_with_id(), if !approvals.tasks.is_empty() => {
                approvals.settle(joined);
                None
            }
        };
        if let Some(step) = maybe_step {
            return step;
        }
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
