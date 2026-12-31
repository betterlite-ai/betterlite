use super::{Accumulator, UsageMode, completion};
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::FutureExt as _;

pub(super) fn run(bytes: &[u8]) -> (Vec<JsonObject>, Option<JsonObject>) {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    let mut frames = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|frame| usage.push(frame, "client", UsageMode::Typed).ok())
        .peekable();
    let counter = frames.peek().and_then(|_| CollectedCounter::bundled());
    let visible = frames.filter_map(|(frame, _)| frame).collect();
    let closing = counter.and_then(|tokens| usage.finish(&tokens).now_or_never()?.ok()?.pop());
    (visible, closing)
}
