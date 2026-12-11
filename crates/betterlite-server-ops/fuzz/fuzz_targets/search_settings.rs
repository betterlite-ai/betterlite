#![no_main]
use betterlite_server_ops::search_settings_routes::decode::{SearchKind, decode_search_settings};
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    for kind in [
        SearchKind::Semantic,
        SearchKind::WebSearch,
        SearchKind::ToolSearch,
    ] {
        let _result = decode_search_settings(bytes, kind);
    }
});
