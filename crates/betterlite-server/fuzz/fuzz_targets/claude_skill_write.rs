#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server::api::claude_skill_write::decode_claude_skill_write;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _decoded = decode_claude_skill_write(body, &ApiLimits::default());
});
