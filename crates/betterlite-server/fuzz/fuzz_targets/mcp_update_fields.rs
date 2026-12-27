#![no_main]

use betterlite_server::app::mcp::server_admin::update::validate_update_fields;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    let _result = validate_update_fields(input);
});
