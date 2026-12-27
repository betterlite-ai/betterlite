#![no_main]
use betterlite_server::routing::router_preview_validation::preview_config;
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    let _result = preview_config(bytes);
});
