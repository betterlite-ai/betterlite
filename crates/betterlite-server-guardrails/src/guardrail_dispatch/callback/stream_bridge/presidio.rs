use std::sync::Arc;

use betterlite_guardrails::cato::error::ModelStreamError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::presidio_streams::StreamEvent;
use tokio::sync::mpsc::{self, Receiver, Sender};

use super::BRIDGE_CAPACITY;
use super::assembly::GuardStreamAssembly;
use super::bridge::{BridgePump, BridgeRun, bridge_stream, pump_source, unix_seconds};
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::stream::{PresidioStream, StreamCall};
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};

pub(super) fn presidio_stream<'stream>(
    callback: &'stream LiveCallback,
    source: ItemStream<'stream>,
    call: IteratorCall<'stream>,
) -> HookStream<'stream> {
    let IteratorCall { request_data, .. } = call;
    let (feed, input) = mpsc::channel::<Result<StreamEvent, ModelStreamError>>(BRIDGE_CAPACITY);
    let (sink, output) = mpsc::channel::<StreamEvent>(BRIDGE_CAPACITY);
    let run: BridgeRun<'stream> = Box::pin(run_presidio(callback, request_data, input, sink));
    let pump: BridgePump<'stream> = Box::pin(pump_source(source, feed));
    bridge_stream(run, pump, output)
}

async fn run_presidio(
    callback: &LiveCallback,
    request_data: &mut Object,
    input: Receiver<Result<StreamEvent, ModelStreamError>>,
    output: Sender<StreamEvent>,
) -> Result<Option<Receiver<StreamItem>>, GuardrailFailure> {
    let assembly = GuardStreamAssembly {
        parts: Arc::clone(&callback.stream_parts),
        now: unix_seconds(callback.clock.as_ref()),
    };
    let call = StreamCall::Presidio(PresidioStream {
        data: request_data,
        assembly: &assembly,
        input,
        output,
    });
    callback
        .live
        .streaming_iterator(call)
        .await
        .map(|_declined| None)
}
