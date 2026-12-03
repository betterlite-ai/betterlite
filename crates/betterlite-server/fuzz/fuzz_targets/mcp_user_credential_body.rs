#![no_main]

use betterlite_server::mcp_user_credential_routes::body::user_credential::decode_user_credential_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| drop(decode_user_credential_request(None, bytes)));
