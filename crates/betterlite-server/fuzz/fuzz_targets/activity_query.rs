#![no_main]

use betterlite_server::spend::activity::query::decode_activity_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let decoded = decode_activity_query(bytes);
    drop(decoded);
});
