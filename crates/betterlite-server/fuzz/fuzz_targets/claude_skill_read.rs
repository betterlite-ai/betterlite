#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server::api::claude_skill_read::decode_claude_skill_read;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let limits = ApiLimits::default();
    let _result = decode_claude_skill_read(bytes, &limits);
});
