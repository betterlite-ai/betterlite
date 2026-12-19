#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::executed_batch_input::decode_executed_batch_input;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_executed_batch_input(bytes, &ApiLimits::default()));
});
