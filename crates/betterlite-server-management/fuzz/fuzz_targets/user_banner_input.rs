#![no_main]

use betterlite_server_management::user_banner_routes::decode::{
    InputKind, decode_user_banner_input,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_user_banner_input(bytes, InputKind::Update));
    drop(decode_user_banner_input(bytes, InputKind::Stored));
});
