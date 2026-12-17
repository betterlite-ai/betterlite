use std::future::poll_fn;
use std::task::{Context, Poll};
use std::time::UNIX_EPOCH;

use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_streaming::collected_assembly::silent::NoCosts;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use tokio::sync::mpsc::{Receiver, Sender};

use super::convert::{FeedEvent, OutputItem};
use crate::guardrail_dispatch::vendor_hook::HookFuture;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

pub(super) type BridgeRun<'stream> = HookFuture<'stream, Option<Receiver<StreamItem>>>;
pub(super) type BridgePump<'stream> = BoxFuture<'stream, Option<StreamLoopError<StreamWrapError>>>;

type HookFailure = StreamHookError<StreamWrapError>;

pub(super) static NO_COSTS: NoCosts = NoCosts;

pub(super) fn unix_seconds(clock: &dyn InvocationClock) -> i64 {
    let seconds = clock
        .now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

enum Event<Raw> {
    Output(Option<Raw>),
    Declined(Option<StreamItem>),
    Pumped(Option<StreamLoopError<StreamWrapError>>),
    Finished(Result<Option<Receiver<StreamItem>>, GuardrailFailure>),
}

// The hook's run, the source pump and both queues, all polled by the stream the client reads
struct Bridge<'stream, Raw> {
    run: Option<BridgeRun<'stream>>,
    pump: Option<BridgePump<'stream>>,
    output: Receiver<Raw>,
    output_open: bool,
    // the input queue a vendor handed back unread, passed through in its place
    declined: Option<Receiver<StreamItem>>,
    failure: Option<HookFailure>,
}

impl<Raw> Bridge<'_, Raw>
where
    Raw: OutputItem,
{
    async fn next_output(&mut self) -> Option<Result<StreamOutput, HookFailure>> {
        while let Some(event) = poll_fn(|context| self.poll_event(context)).await {
            match event {
                Event::Output(Some(raw)) => match raw.into_stream_item() {
                    Ok(item) => return Some(Ok(StreamOutput::Item(item))),
                    Err(failure) => {
                        self.output_open = false;
                        self.stop(StreamLoopError::Guardrail { source: failure });
                    }
                },
                Event::Declined(Some(item)) => return Some(Ok(StreamOutput::Item(item))),
                Event::Output(None) => self.output_open = false,
                Event::Declined(None) => self.declined = None,
                Event::Pumped(None) => self.pump = None,
                Event::Pumped(Some(error)) => self.stop(error),
                Event::Finished(Ok(None)) => {
                    self.run = None;
                    self.pump = None;
                }
                Event::Finished(Ok(Some(handed))) => {
                    self.run = None;
                    self.declined = Some(handed);
                }
                Event::Finished(Err(failure)) => {
                    self.stop(StreamLoopError::Guardrail { source: failure });
                }
            }
        }
        self.failure.take().map(Err)
    }

    // Dropping the run closes the hook's output, so what it wrote before the failure still reaches the client first
    fn stop(&mut self, error: StreamLoopError<StreamWrapError>) {
        self.run = None;
        self.pump = None;
        self.failure = Some(StreamHookError::Loop(error));
    }

    fn poll_event(&mut self, context: &mut Context<'_>) -> Poll<Option<Event<Raw>>> {
        if self.output_open
            && let Poll::Ready(item) = self.output.poll_recv(context)
        {
            return Poll::Ready(Some(Event::Output(item)));
        }
        if let Some(declined) = self.declined.as_mut()
            && let Poll::Ready(item) = declined.poll_recv(context)
        {
            return Poll::Ready(Some(Event::Declined(item)));
        }
        if let Some(pumping) = self.pump.as_mut()
            && let Poll::Ready(end) = pumping.poll_unpin(context)
        {
            return Poll::Ready(Some(Event::Pumped(end)));
        }
        if let Some(running) = self.run.as_mut()
            && let Poll::Ready(done) = running.poll_unpin(context)
        {
            return Poll::Ready(Some(Event::Finished(done)));
        }
        let waiting = self.output_open
            || self.declined.is_some()
            || self.pump.is_some()
            || self.run.is_some();
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(None)
        }
    }
}

// Feeds the hook's input until the source ends, fails, or the hook stops reading
pub(super) async fn pump_source<Target>(
    mut source: ItemStream<'_>,
    feed: Sender<Target>,
) -> Option<StreamLoopError<StreamWrapError>>
where
    Target: FeedEvent,
{
    while let Some(next) = source.next().await {
        let item = match next {
            Ok(item) => item,
            Err(error) => return Some(StreamLoopError::Source { source: error }),
        };
        let converted = match Target::from_item(item) {
            Ok(converted) => converted,
            Err(failure) => return Some(StreamLoopError::Guardrail { source: failure }),
        };
        if feed.send(converted).await.is_err() {
            return None;
        }
    }
    None
}

pub(super) fn bridge_stream<'stream, Raw>(
    run: BridgeRun<'stream>,
    pump: BridgePump<'stream>,
    output: Receiver<Raw>,
) -> HookStream<'stream>
where
    Raw: OutputItem,
{
    let bridge = Bridge {
        run: Some(run),
        pump: Some(pump),
        output,
        output_open: true,
        declined: None,
        failure: None,
    };
    Box::pin(stream::unfold(bridge, |mut state| async move {
        let next = state.next_output().await?;
        Some((next, state))
    }))
}
