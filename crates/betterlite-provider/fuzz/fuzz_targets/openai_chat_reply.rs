#![no_main]

#[path = "openai_chat_reply/tests.rs"]
mod tests;

use betterlite_provider::bedrock_dispatch::frames::projection::{UsageMode, frame};
use betterlite_provider::openai_dispatch::completion;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _buffered = completion(bytes, Some("client"));
    let _frame = frame(bytes, "client", true, UsageMode::Typed);
});
