#![no_main]

use betterlite_server_passthrough::passthrough_speech_routes::azure::azure_speech_clean_path;
use betterlite_server_passthrough::passthrough_speech_routes::testing::clean_path_holds;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let cleaned = azure_speech_clean_path(text);
    assert!(clean_path_holds(&cleaned), "{text} cleaned to {cleaned}");
});
