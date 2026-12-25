#![cfg(test)]

use std::sync::Arc;

use betterlite_openai::chat::ChatMessage;
use betterlite_vertex::model_policy::error::VertexAiError;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    EXCHANGE_TIMEOUT, client, input, production_handlers, request_complete, seed_credentials,
};
use crate::live_catalog::LiveCatalog;
use crate::vertex_partner_dispatch::completion;
use crate::vertex_partner_dispatch::error::VertexPartnerCompletionError;
use crate::vertex_partner_dispatch::{VertexPartnerInput, VertexPartnerResult, VertexPartnerRoute};

const CHAT: &str = r#"{"id":"chatcmpl-fixture","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
const SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[rstest]
#[case::gemma(VertexPartnerRoute::Gemma, "gemma/gemma-3-12b-it")]
#[case::garden(VertexPartnerRoute::ModelGarden, "openai/123")]
#[case::count(VertexPartnerRoute::CountTokens, "mistral-large")]
#[case::mistral(VertexPartnerRoute::Partner, "mistral-large")]
#[case::jamba(VertexPartnerRoute::Partner, "jamba-1.5-large")]
#[case::fim(VertexPartnerRoute::Partner, "codestral")]
#[tokio::test]
async fn production_success(#[case] route: VertexPartnerRoute, #[case] model: &str) {
    let (kind, body, captured) = call_upstream(route, model, false).await;
    assert!(
        captured
            .to_ascii_lowercase()
            .contains("authorization: bearer partner-token")
    );
    if route == VertexPartnerRoute::CountTokens {
        assert_eq!(kind, "count");
        assert!(body.contains("\"input_tokens\":11"));
        assert!(body.contains("vertex_ai_partner_models"));
    } else {
        assert_eq!(kind, if model == "codestral" { "text" } else { "chat" });
        assert!(body.contains("hello"));
        assert!(body.contains("stop"));
    }
}

#[rstest]
#[case::gemma(VertexPartnerRoute::Gemma, "gemma/gemma-3-12b-it")]
#[case::garden(VertexPartnerRoute::ModelGarden, "openai/123")]
#[case::fim(VertexPartnerRoute::Partner, "codestral")]
#[tokio::test]
async fn production_stream(#[case] route: VertexPartnerRoute, #[case] model: &str) {
    let (kind, body, _) = call_upstream(route, model, true).await;
    assert_eq!(kind, "stream");
    assert!(body.contains("hello"));
}

async fn call_upstream(
    route: VertexPartnerRoute,
    model: &str,
    stream: bool,
) -> (&'static str, String, String) {
    let body = reply_body(route, stream);
    let mut request = input(model, "{}");
    request.route = route;
    request
        .optional_params
        .insert("stream".to_owned(), serde_json::json!(stream));
    request
        .litellm_params
        .insert("text_completion".to_owned(), serde_json::json!(true));
    request.messages =
        serde_json::from_str::<Vec<ChatMessage>>(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let (result, mut upstream) = invoke(request, body, 200).await;
    let (kind, encoded) = encode_reply(result.unwrap()).await;
    let captured = timeout(EXCHANGE_TIMEOUT, upstream.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    (kind, encoded, captured)
}

pub(super) async fn invoke(
    mut request: VertexPartnerInput,
    response: String,
    status: u16,
) -> (
    Result<VertexPartnerResult, VertexPartnerCompletionError>,
    JoinSet<String>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(exchange(listener, response, status));
    request.api_base = Some(format!("http://{address}/vertex/{}", request.model));
    let handlers = production_handlers();
    seed_credentials(&handlers);
    let result = timeout(
        EXCHANGE_TIMEOUT,
        Box::pin(completion(
            request,
            &LiveCatalog::bundled_map(Arc::default()).load(),
            &handlers,
            &client(),
        )),
    )
    .await
    .unwrap();
    (result, tasks)
}

#[test]
fn captured_call_future_stays_small() {
    let future = invoke(input("mistral-large", "{}"), CHAT.to_owned(), 200);
    let size = size_of_val(&future);
    assert!(size < 8192_usize, "captured call future uses {size} bytes");
}

pub(super) async fn encode_reply(reply: VertexPartnerResult) -> (&'static str, String) {
    match reply {
        VertexPartnerResult::Chat(value) => ("chat", serde_json::to_string(&value).unwrap()),
        VertexPartnerResult::Text(value) => ("text", serde_json::to_string(&value).unwrap()),
        VertexPartnerResult::Count(value) => ("count", serde_json::to_string(&value).unwrap()),
        VertexPartnerResult::Stream(mut source) => {
            let first = timeout(EXCHANGE_TIMEOUT, source.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            ("stream", serde_json::to_string(&first).unwrap())
        }
    }
}

fn reply_body(route: VertexPartnerRoute, stream: bool) -> String {
    match route {
        VertexPartnerRoute::Gemma => format!(r#"{{"predictions":{CHAT}}}"#),
        VertexPartnerRoute::CountTokens => String::from(r#"{"input_tokens":11}"#),
        VertexPartnerRoute::Partner | VertexPartnerRoute::ModelGarden => {
            if stream {
                SSE.to_owned()
            } else {
                CHAT.to_owned()
            }
        }
    }
}

pub(super) async fn exchange(listener: TcpListener, body: String, status: u16) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    let mut buffer = [0_u8; 2048];
    while !request_complete(&request) {
        let count = socket.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0);
        request.extend_from_slice(&buffer[..count]);
    }
    let response = format!(
        "HTTP/1.1 {status} Fixture\r\nx-upstream-marker: retained\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    String::from_utf8(request).unwrap()
}

#[tokio::test]
async fn openai_error_preserves_status_and_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(exchange(listener, String::from("denied"), 429));
    let handlers = production_handlers();
    seed_credentials(&handlers);
    let mut request = input("meta/llama-3.3-70b-instruct-maas", "{}");
    request.api_base = Some(format!("http://{address}"));
    let error = timeout(
        EXCHANGE_TIMEOUT,
        Box::pin(completion(
            request,
            &LiveCatalog::bundled_map(Arc::default()).load(),
            &handlers,
            &client(),
        )),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    let failure = execute_error(error);
    assert_eq!(failure.status_code, 429);
    assert!(failure.message.contains("denied"));
    assert_eq!(
        failure
            .headers
            .unwrap()
            .get("x-upstream-marker")
            .map(String::as_str),
        Some("retained")
    );
    tasks.join_next().await.unwrap().unwrap();
}

#[tokio::test]
async fn claude_remote_media_uses_url_policy() {
    let handlers = production_handlers();
    seed_credentials(&handlers);
    let mut request = input("claude-sonnet-4-6", "{}");
    request.messages = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"http://127.0.0.1/private.png"}}]}]"#,
    ).unwrap();
    let error = timeout(
        EXCHANGE_TIMEOUT,
        Box::pin(completion(
            request,
            &LiveCatalog::bundled_map(Arc::default()).load(),
            &handlers,
            &client(),
        )),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert!(execute_error(error).message.contains("rejected"));
}

// the provider's own answer, which keeps its status, message and headers
pub(super) fn execute_error(error: VertexPartnerCompletionError) -> VertexAiError {
    match error {
        VertexPartnerCompletionError::Execute(source) => source,
        other @ (VertexPartnerCompletionError::Configured(_)
        | VertexPartnerCompletionError::Credentials(_)
        | VertexPartnerCompletionError::Prepare(_)) => {
            panic!("the failure is the provider's answer, not {other:?}")
        }
    }
}
