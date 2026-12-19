#![cfg(test)]

use betterlite_core::api::chat_response_stream::source::AsyncChunkStream as _;
use betterlite_http::error::HttpError;
use betterlite_openai::compatible_line_stream::Mode;
use futures_util::StreamExt as _;
use futures_util::stream::iter;

use crate::compatible_chat_call::stream::{Bytes, CompatibleChatStream, lines};
use crate::vertex_partner_dispatch::compatible::CompatibleStreamBridge;

const MODEL: &str = "meta/llama-3.3-70b-instruct-maas";
const BODY_LIMIT: usize = 0x0010_0000;

// The role event and the blank separators decode to the same empty chunk; LiteLLM yields neither as content.
const SSE: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello!\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn llama_stream_drops_blank_chunks_and_repairs_the_first() {
    let body: Bytes = iter([Ok::<Vec<u8>, HttpError>(SSE.as_bytes().to_vec())]).boxed();
    let mut bridge = CompatibleStreamBridge::new(
        CompatibleChatStream::Lines(lines(body, BODY_LIMIT, Mode::Async)),
        Some(MODEL.to_owned()),
    );
    let mut replied = Vec::new();
    while let Some(chunk) = bridge
        .next_chunk()
        .await
        .expect("the compatible stream decodes")
    {
        replied.push(serde_json::to_value(chunk).expect("a relayed chunk serializes"));
    }
    assert_eq!(replied.len(), 4);
    assert_eq!(
        replied[0].pointer("/choices/0/delta/role"),
        Some(&serde_json::json!("assistant"))
    );
    let provider = replied[0]
        .pointer("/choices/0/delta/provider_specific_fields")
        .expect("the repaired delta carries the provider specifics");
    assert_eq!(provider.to_string(), "{}");
    assert_eq!(
        replied[1].pointer("/choices/0/delta/content"),
        Some(&serde_json::json!("Hello!"))
    );
    assert_eq!(
        replied[2].pointer("/choices/0/delta/tool_calls/0/function/name"),
        Some(&serde_json::json!("lookup"))
    );
    assert_eq!(
        replied[3].pointer("/choices/0/finish_reason"),
        Some(&serde_json::json!("stop"))
    );
}
