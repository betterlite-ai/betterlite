#![no_main]
use betterlite_server_management::ui_sessions::decode::decode_password_change_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_password_change_request(bytes));
});
