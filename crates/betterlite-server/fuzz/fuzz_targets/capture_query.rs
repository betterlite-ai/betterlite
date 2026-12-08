#![no_main]

use betterlite_server::spend::capture_route::query::decode_capture_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let decoded = decode_capture_query(bytes);
    drop(decoded);
});
