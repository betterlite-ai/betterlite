mod tests;

use std::future::poll_fn;
use std::task::{Context, Poll};

use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use tokio::sync::mpsc::{self, Receiver, Sender};

use super::LiveCallback;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::pass_through;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

// LiteLLM's iterator hooks pull one item at a time, so the vendor never runs more than one item behind the source
const BRIDGE_CAPACITY: usize = 1;

type HookFailure = StreamHookError<StreamWrapError>;

// The Override hook of the held guardrail's LiteLLM class
pub(super) fn iterator_hook<'stream>(
    callback: &'stream LiveCallback,
    source: ItemStream<'stream>,
    call: IteratorCall<'stream>,
) -> HookStream<'stream> {
    match callback.live.as_ref() {
        LiveGuardrail::Vendor(hook) => vendor_stream(hook.as_ref(), source, call),
        // B10333 brings the stream services and the assembly these two read, and until then no stream skips them
        LiveGuardrail::ToolPermission(_) | LiveGuardrail::Presidio(_) => {
            let name = callback.base.settings.guardrail_name.as_deref();
            let failure = GuardrailFailure::Other(format!(
                "guardrail {} cannot scan a streamed response yet, so the stream stops",
                name.unwrap_or("None")
            ));
            let stopped = StreamHookError::Loop(StreamLoopError::Guardrail { source: failure });
            Box::pin(stream::iter([Err::<StreamOutput, HookFailure>(stopped)]))
        }
        LiveGuardrail::ToolPolicy(_)
        | LiveGuardrail::Compression
        | LiveGuardrail::SemanticGuard(_)
        | LiveGuardrail::VigilGuard(_)
        | LiveGuardrail::Typesafe(_)
        | LiveGuardrail::Xecguard(_) => pass_through(source),
    }
}

fn vendor_stream<'stream>(
    hook: &'stream dyn VendorHook,
    source: ItemStream<'stream>,
    call: IteratorCall<'stream>,
) -> HookStream<'stream> {
    let IteratorCall {
        user_api_key_dict,
        request_data,
        ..
    } = call;
    let (feed, input) = mpsc::channel(BRIDGE_CAPACITY);
    let (sink, output) = mpsc::channel(BRIDGE_CAPACITY);
    let vendor = VendorStream {
        key: user_api_key_dict,
        data: request_data,
        input,
        output: sink,
    };
    let bridge = VendorBridge {
        run: Some(hook.streaming_iterator(vendor)),
        pump: Some(Box::pin(pump(source, feed))),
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

// Feeds the vendor's input until the source ends, fails, or the vendor stops reading
async fn pump(mut source: ItemStream<'_>, feed: Sender<StreamItem>) -> Option<StreamWrapError> {
    while let Some(next) = source.next().await {
        match next {
            Ok(item) => {
                if feed.send(item).await.is_err() {
                    return None;
                }
            }
            Err(error) => return Some(error),
        }
    }
    None
}

enum Event<'stream> {
    Output(Option<StreamItem>),
    Declined(Option<StreamItem>),
    Pumped(Option<StreamWrapError>),
    Finished(Result<Option<VendorStream<'stream>>, GuardrailFailure>),
}

// The vendor's run, the source pump and both queues, all polled by the stream the client reads
struct VendorBridge<'stream> {
    run: Option<HookFuture<'stream, Option<VendorStream<'stream>>>>,
    pump: Option<BoxFuture<'stream, Option<StreamWrapError>>>,
    output: Receiver<StreamItem>,
    output_open: bool,
    // the input queue a vendor handed back unread, passed through in its place
    declined: Option<Receiver<StreamItem>>,
    failure: Option<HookFailure>,
}

impl<'stream> VendorBridge<'stream> {
    async fn next_output(&mut self) -> Option<Result<StreamOutput, HookFailure>> {
        while let Some(event) = poll_fn(|context| self.poll_event(context)).await {
            match event {
                Event::Output(Some(item)) | Event::Declined(Some(item)) => {
                    return Some(Ok(StreamOutput::Item(item)));
                }
                Event::Output(None) => self.output_open = false,
                Event::Declined(None) => self.declined = None,
                Event::Pumped(None) => self.pump = None,
                Event::Pumped(Some(error)) => self.stop(StreamLoopError::Source { source: error }),
                Event::Finished(Ok(None)) => {
                    self.run = None;
                    self.pump = None;
                }
                Event::Finished(Ok(Some(handed))) => {
                    self.run = None;
                    self.declined = Some(handed.input);
                }
                Event::Finished(Err(failure)) => {
                    self.stop(StreamLoopError::Guardrail { source: failure });
                }
            }
        }
        self.failure.take().map(Err)
    }

    // Dropping the run closes the vendor's output, so what it wrote before the failure still reaches the client first
    fn stop(&mut self, error: StreamLoopError<StreamWrapError>) {
        self.run = None;
        self.pump = None;
        self.failure = Some(StreamHookError::Loop(error));
    }

    fn poll_event(&mut self, context: &mut Context<'_>) -> Poll<Option<Event<'stream>>> {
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
