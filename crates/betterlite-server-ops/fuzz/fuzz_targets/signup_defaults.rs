#![no_main]

use betterlite_server_ops::signup_defaults_routes::decode::{SignupKind, decode_signup_defaults};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_signup_defaults(bytes, SignupKind::User));
    drop(decode_signup_defaults(bytes, SignupKind::Team));
});
