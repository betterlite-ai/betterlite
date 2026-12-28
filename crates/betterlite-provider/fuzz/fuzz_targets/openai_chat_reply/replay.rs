use super::{Accumulator, UsageMode, completion};
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::FutureExt as _;

pub(super) fn run(bytes: &[u8]) -> (Vec<JsonObject>, Option<JsonObject>) {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    let mut accepted = false;
    let mut visible = Vec::new();
    for frame in bytes.split(|byte| *byte == b'\n') {
        if let Ok(body) = usage.push(frame, "client", UsageMode::Typed) {
            accepted = true;
            visible.extend(body);
        }
    }
    if !accepted {
        return (visible, None);
    }
    let closing = CollectedCounter::bundled().and_then(|counter| {
        let mut frames = usage.finish(&counter).now_or_never()?.ok()?;
        frames.pop().map(|frame| frame.body)
    });
    (visible, closing)
}
