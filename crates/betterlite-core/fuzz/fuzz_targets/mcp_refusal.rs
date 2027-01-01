#![no_main]

use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_http::{error::StreamReadError, proxy::UpstreamResponse};
use betterlite_openai::chat::execution::ChatError;
use http::HeaderMap;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let response = Box::new(UpstreamResponse {
        status: 400,
        headers: HeaderMap::new(),
        body: bytes.to_vec(),
    });
    let failure = ChatMcpError::Completion(ChatError::Provider { response });
    drop(StreamReadError::from(failure));
});
