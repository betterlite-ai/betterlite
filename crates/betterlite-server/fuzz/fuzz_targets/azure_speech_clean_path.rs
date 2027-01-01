#![no_main]

use betterlite_server_passthrough::passthrough_speech_routes::azure::azure_speech_clean_path;
use betterlite_server_passthrough::passthrough_speech_routes::testing::clean_path_holds;
use libfuzzer_sys::fuzz_target;

// the mounted /azure_speech capture reaches the cleaner with whatever text the caller sent
fuzz_target!(|endpoint: &str| {
    let cleaned = azure_speech_clean_path(endpoint);
    assert!(
        clean_path_holds(&cleaned),
        "{endpoint} cleaned to {cleaned}"
    );
});
