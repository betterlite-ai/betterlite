#![no_main]

use betterlite_server_spend::finops::vantage_routes::body::decode_vantage_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _issues = decode_vantage_body(body);
});
