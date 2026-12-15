#![no_main]

use betterlite_server::routing::fallback_management::parse;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _parsed = parse(body);
});
