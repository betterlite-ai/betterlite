#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::audio_routes::decode_speech_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _outcome = decode_speech_request(body, &ApiLimits::default());
});
