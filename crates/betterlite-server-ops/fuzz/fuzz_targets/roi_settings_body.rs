#![no_main]

use betterlite_server_ops::roi_settings::route::parse_update_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(parse_update_body(body));
});
