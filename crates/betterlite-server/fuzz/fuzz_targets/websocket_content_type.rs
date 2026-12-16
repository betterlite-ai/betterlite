#![no_main]

use betterlite_server::auth::auth_route_patterns::key_auth::is_form_content_type;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|content_type: &[u8]| {
    let _is_form = is_form_content_type(content_type);
});
