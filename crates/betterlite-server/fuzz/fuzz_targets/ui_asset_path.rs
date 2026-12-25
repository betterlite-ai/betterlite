#![no_main]

use betterlite_server::app::edge::ui::assets::decode_ui_asset_path;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(path) = decode_ui_asset_path(input) {
        assert!(input.len() <= 8192);
        assert!(!path.starts_with('/'));
        assert!(!path.split('/').any(|part| part == ".."));
    }
});
