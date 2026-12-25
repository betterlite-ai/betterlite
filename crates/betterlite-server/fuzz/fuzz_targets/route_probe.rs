#![no_main]
use betterlite_server_inference::auto_router_preview::route_probe;
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    let _result = route_probe(bytes);
});
