#![no_main]

use betterlite_server_management::microsoft_group_sync::decode::{
    decode_microsoft_graph_page, decode_service_principal_page,
};
use libfuzzer_sys::fuzz_target;

// the first byte picks the page shape: b'0' for /me/memberOf, b'1' for appRoleAssignedTo
fuzz_target!(|bytes: &[u8]| {
    if let Some((kind, body)) = bytes.split_first() {
        match *kind {
            b'0' => {
                let _directory = decode_microsoft_graph_page(body);
            }
            b'1' => {
                let _assignment = decode_service_principal_page(body);
            }
            _ => {}
        }
    }
});
