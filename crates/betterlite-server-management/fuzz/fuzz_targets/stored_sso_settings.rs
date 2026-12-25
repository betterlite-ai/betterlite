#![no_main]

use betterlite_server_management::sso_settings_routes::decode::decode_stored_sso_settings;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    drop(decode_stored_sso_settings(data));
});
