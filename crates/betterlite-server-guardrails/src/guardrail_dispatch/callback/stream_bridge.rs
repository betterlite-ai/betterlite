mod assembly;
mod bridge;
mod convert;
mod presidio;
mod tests;
mod tool;

use tokio::sync::mpsc;

use self::bridge::{BridgePump, BridgeRun, bridge_stream, pump_source};
use super::LiveCallback;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::vendor_hook::VendorHook;
use crate::guardrails::callback_caps::traits::pass_through;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};

// LiteLLM's iterator hooks pull one item at a time, so the hook never runs more than one item behind the source
const BRIDGE_CAPACITY: usize = 1;

// The Override hook of the held guardrail's LiteLLM class
pub(super) fn iterator_hook<'stream>(
    callback: &'stream LiveCallback,
    source: ItemStream<'stream>,
    call: IteratorCall<'stream>,
) -> HookStream<'stream> {
    match callback.live.as_ref() {
        LiveGuardrail::Vendor(hook) => vendor_stream(hook.as_ref(), source, call),
        LiveGuardrail::ToolPermission(_) => tool::tool_stream(callback, source),
        LiveGuardrail::Presidio(_) => presidio::presidio_stream(callback, source, call),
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
    let run: BridgeRun<'stream> = Box::pin(async move {
        let handed = hook.streaming_iterator(vendor).await?;
        Ok(handed.map(|stream| stream.input))
    });
    let pump: BridgePump<'stream> = Box::pin(pump_source(source, feed));
    bridge_stream(run, pump, output)
}
