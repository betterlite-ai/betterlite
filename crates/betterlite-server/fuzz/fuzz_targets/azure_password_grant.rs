#![no_main]
use betterlite_server::api::managed_file_routes::dispatch::azure::password::password_grant;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _grant = password_grant(bytes, "client");
});
