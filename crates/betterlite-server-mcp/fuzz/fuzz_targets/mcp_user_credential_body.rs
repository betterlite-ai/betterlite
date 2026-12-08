#![no_main]

use betterlite_server_mcp::mcp_user_credential_routes::body::decode_object;
use betterlite_server_mcp::mcp_user_credential_routes::types::MCPUserCredentialRequest;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| drop(decode_object::<MCPUserCredentialRequest>(None, bytes)));
