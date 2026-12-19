#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server::api::fine_tuning_routes::body::decode_fine_tuning_create;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_fine_tuning_create(body, &ApiLimits::default()));
});
