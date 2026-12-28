use super::{Accumulator, UsageMode, completion};
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::FutureExt as _;

pub(super) fn run(bytes: &[u8]) -> (Vec<JsonObject>, Option<JsonObject>) {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    let mut parsed = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|frame| usage.push(frame, "client", UsageMode::Typed).ok())
        .peekable();
    if parsed.peek().is_none() {
        return (Vec::new(), None);
    }
    let visible = parsed.flatten().collect();
    let closing = CollectedCounter::bundled().and_then(|counter| {
        let mut frames = usage.finish(&counter).now_or_never()?.ok()?;
        frames.pop()
    });
    (visible, closing)
}
