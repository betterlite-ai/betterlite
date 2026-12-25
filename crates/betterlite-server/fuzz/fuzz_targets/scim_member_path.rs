#![no_main]

use betterlite_server::scim_user_patch::{MemberPath, decode_scim_member_path};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_scim_member_path(bytes, MemberPath::Groups));
    drop(decode_scim_member_path(bytes, MemberPath::Members));
});
