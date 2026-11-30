#![no_main]

use betterlite_server::passthrough_saas_routes::tinyfish::tinyfish_body_fields;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    let _fields = tinyfish_body_fields("application/json", body);
});
