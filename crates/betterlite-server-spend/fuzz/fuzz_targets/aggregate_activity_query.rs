#![no_main]

use betterlite_server_spend::aggregate_activity_routes::testing::parse_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _parsed = parse_query(bytes);
});
