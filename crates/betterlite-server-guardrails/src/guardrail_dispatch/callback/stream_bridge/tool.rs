use std::sync::Arc;

use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::tool_permission_responses::buffer_overflow::StreamBufferLimits;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use tokio::sync::mpsc::{self, Receiver, Sender};

use super::BRIDGE_CAPACITY;
use super::assembly::GuardStreamAssembly;
use super::bridge::{BridgePump, BridgeRun, NO_COSTS, bridge_stream, pump_source, unix_seconds};
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::stream::{StreamCall, ToolStream};
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream};

pub(super) fn tool_stream<'stream>(
    callback: &'stream LiveCallback,
    source: ItemStream<'stream>,
) -> HookStream<'stream> {
    let (feed, input) = mpsc::channel(BRIDGE_CAPACITY);
    let (sink, output) = mpsc::channel(BRIDGE_CAPACITY);
    let run: BridgeRun<'stream> = Box::pin(run_tool(callback, input, sink));
    let pump: BridgePump<'stream> = Box::pin(pump_source(source, feed));
    bridge_stream(run, pump, output)
}

async fn run_tool(
    callback: &LiveCallback,
    input: Receiver<StreamItem>,
    output: Sender<StreamItem>,
) -> Result<Option<Receiver<StreamItem>>, GuardrailFailure> {
    let services = StreamServices {
        costs: &NO_COSTS,
        counter: &callback.stream_parts.counter,
        redactor: Arc::clone(&callback.stream_parts.redactor),
        ids: callback.stream_parts.ids.as_ref(),
        now: unix_seconds(callback.clock.as_ref()),
    };
    let call: StreamCall<'_, GuardStreamAssembly> = StreamCall::ToolPermission(ToolStream {
        limits: StreamBufferLimits::default(),
        services: &services,
        input,
        output,
    });
    callback
        .live
        .streaming_iterator(call)
        .await
        .map(|_declined| None)
}
