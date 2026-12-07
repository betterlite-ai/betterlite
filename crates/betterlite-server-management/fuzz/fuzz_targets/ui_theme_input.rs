#![no_main]

use betterlite_server_management::ui_theme_routes::fuzz_ui_theme_input;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _decoded = fuzz_ui_theme_input(data);
});
