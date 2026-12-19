#![no_main]

use betterlite_server_management::onboarding_routes::input::decode_claim;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_claim(None, bytes);
});
