#![no_main]

use betterlite_server_management::user_activity::query::decode;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(text) = str::from_utf8(bytes) {
        drop(decode(Some(text)));
    }
});
