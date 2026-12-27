#![no_main]

#[path = "openai_chat_reply/tests.rs"]
mod tests;

use betterlite_provider::bedrock_dispatch::frames::projection::consolidate;
use betterlite_provider::openai_dispatch::completion;
use futures_executor::block_on;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _buffered = completion(bytes, Some("client"));
    let input = stream::iter([Ok(bytes.to_vec())]).boxed();
    let _frames = block_on(
        consolidate(input, br#"{"stream_options":{"include_usage":true}}"#, None)
            .try_collect::<Vec<_>>(),
    );
});
