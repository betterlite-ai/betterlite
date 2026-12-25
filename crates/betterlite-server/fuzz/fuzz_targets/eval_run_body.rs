#![no_main]

use betterlite_server::api::eval_run_lifecycle_routes::decode_run_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_run_body(bytes);
});
