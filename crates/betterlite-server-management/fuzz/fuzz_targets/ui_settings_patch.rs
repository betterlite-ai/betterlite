#![no_main]

use betterlite_server_management::ui_settings_routes::decode::decode_ui_settings_patch;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    drop(decode_ui_settings_patch(data));
});
