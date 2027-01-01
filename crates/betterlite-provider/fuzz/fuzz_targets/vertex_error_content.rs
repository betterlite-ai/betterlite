#![no_main]

use betterlite_provider::api::fine_tuning_dispatch::provider_error::masked_content;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _sanitized = masked_content(bytes);
});
