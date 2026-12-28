#![no_main]

#[path = "openai_chat_reply/tests.rs"]
mod tests;

use betterlite_provider::bedrock_dispatch::frames::projection::UsageMode;
use betterlite_provider::openai_dispatch::completion;
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _buffered = completion(bytes, Some("client"));
    let mut usage = Accumulator::default();
    for frame in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let _visible = usage.push(frame, "client", UsageMode::Typed);
    }
    let _closing = usage.finish();
});
