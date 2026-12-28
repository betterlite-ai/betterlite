use super::{Accumulator, UsageMode, completion};
use betterlite_models::model_registration::JsonObject;

pub(super) fn run(bytes: &[u8]) -> (Vec<JsonObject>, Option<JsonObject>) {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    let mut visible = Vec::new();
    for frame in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let Ok(Some(body)) = usage.push(frame, "client", UsageMode::Typed) {
            visible.push(body);
        }
    }
    let closing = usage.finish().ok().and_then(|mut frames| frames.pop());
    (visible, closing.map(|frame| frame.body))
}
