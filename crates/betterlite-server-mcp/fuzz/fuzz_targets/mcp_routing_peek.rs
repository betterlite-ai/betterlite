#![no_main]
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_server_mcp::mcp::transport_checks::peek::{
    has_top_level_method, initialize_client_info, is_initialize_request, is_jsonrpc_response,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _initialize = is_initialize_request(bytes);
    let _client = initialize_client_info(bytes);
    let _response = is_jsonrpc_response(bytes);
    let _method = has_top_level_method(&decode_replacing_invalid(bytes));
});
