#![no_main]

use betterlite_server::routing::router_weights::parse;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _parsed = parse(bytes);
});
