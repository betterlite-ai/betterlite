#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_vertex::model_policy::error::VertexAiError;
use tokio::time::timeout;

use super::success::{execute_error, invoke};
use super::{EXCHANGE_TIMEOUT, LOCATION, PROJECT, object, routed};
use crate::vertex_partner_dispatch::error::VertexPartnerCompletionError;
use crate::vertex_partner_dispatch::{VertexPartnerInput, VertexPartnerResult, VertexPartnerRoute};
use betterlite_openai::openai_base_config::Object;

#[derive(Clone, Copy)]
enum ReplyKind {
    Stream,
    Chat,
    Failure,
}

pub(super) async fn capture_endpoint(route: VertexPartnerRoute, model: &str, params: &str) {
    let kind = if params.contains(r#""stream":true"#) {
        ReplyKind::Stream
    } else if model.starts_with("claude-")
        || model.starts_with("meta/")
        || model.starts_with("openai/gpt-oss")
    {
        ReplyKind::Chat
    } else {
        ReplyKind::Failure
    };
    let status = match kind {
        ReplyKind::Chat | ReplyKind::Stream => 200_u16,
        ReplyKind::Failure => 429_u16,
    };
    let outgoing = request(route, model, params);
    let (result, mut tasks) = invoke(outgoing, response_body(model, kind).to_owned(), status).await;
    verify_reply(result, route, model, kind).await;
    let received = timeout(EXCHANGE_TIMEOUT, tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    verify_wire(&received, route, model, matches!(kind, ReplyKind::Stream));
}

fn response_body(model: &str, kind: ReplyKind) -> &'static str {
    match (model.starts_with("claude-"), kind) {
        (true, ReplyKind::Stream) => {
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        }
        (true, ReplyKind::Chat | ReplyKind::Failure) => {
            r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}],"model":"claude-sonnet-4-6","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#
        }
        (false, ReplyKind::Stream) => {
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n"
        }
        (false, ReplyKind::Chat) => {
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"meta/llama-3.3-70b-instruct-maas","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#
        }
        (false, ReplyKind::Failure) => "denied",
    }
}

fn request(route: VertexPartnerRoute, model: &str, params: &str) -> VertexPartnerInput {
    let mut request = VertexPartnerInput {
        messages: serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap(),
        optional_params: object(params),
        ..routed(route, model)
    };
    if model.starts_with("mistral")
        || model.starts_with("jamba")
        || model.starts_with("codestral")
        || model.starts_with("openai/")
    {
        request.extra_headers.insert(
            String::from("x-deployment-only"),
            String::from("not-forwarded"),
        );
    }
    if model.contains("codestral") {
        request
            .litellm_params
            .insert(String::from("text_completion"), serde_json::json!(true));
    }
    request
}

fn verify_wire(request: &str, route: VertexPartnerRoute, model: &str, stream: bool) {
    let path = expected_path(route, model, stream);
    assert!(
        request.starts_with(&format!("POST {path} HTTP/1.1\r\n")),
        "{request}"
    );
    let head = request
        .split_once("\r\n\r\n")
        .unwrap()
        .0
        .to_ascii_lowercase();
    assert!(head.contains("authorization: bearer partner-token"));
    if model.starts_with("openai/gpt-oss") {
        assert!(head.contains("x-deployment-only: not-forwarded"));
    } else {
        assert!(!head.contains("x-deployment-only"));
    }
    let body = captured_body(request);
    verify_body(&body, route, model);
    verify_token_params(&body, model, stream);
}

fn expected_path(route: VertexPartnerRoute, model: &str, stream: bool) -> String {
    let base = format!("/vertex/{model}");
    match route {
        VertexPartnerRoute::CountTokens => format!(
            "{base}/v1/projects/{PROJECT}/locations/{LOCATION}/publishers/mistralai/models/count-tokens:rawPredict"
        ),
        VertexPartnerRoute::Gemma => format!("{base}:predict"),
        VertexPartnerRoute::ModelGarden => format!("{base}/chat/completions"),
        VertexPartnerRoute::Partner => {
            if model.starts_with("meta/") || model.starts_with("openai/") {
                format!(
                    "{base}/v1/projects/{PROJECT}/locations/{LOCATION}/endpoints/openapi/chat/completions"
                )
            } else if stream {
                format!("{base}:streamRawPredict?alt=sse")
            } else {
                format!("{base}:rawPredict")
            }
        }
    }
}

pub(super) fn captured_body(request: &str) -> Object {
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    object(body)
}

fn verify_body(body: &Object, route: VertexPartnerRoute, model: &str) {
    if route == VertexPartnerRoute::Gemma {
        assert_eq!(
            body,
            &object(
                r#"{"instances":[{"@requestFormat":"chatCompletions","messages":[{"role":"user","content":"hello"}]}]}"#
            )
        );
    } else if model.starts_with("claude-") {
        assert_eq!(body["anthropic_version"], "vertex-2023-10-16");
        assert!(!body.contains_key("is_vertex_request"));
    } else if route == VertexPartnerRoute::ModelGarden {
        assert_eq!(body["model"], "");
    } else {
        assert_eq!(body["model"], model);
    }
}

fn verify_token_params(body: &Object, model: &str, stream: bool) {
    if model.starts_with("meta/") && !stream {
        assert_eq!(body["max_tokens"], 7_u64);
        assert!(!body.contains_key("max_completion_tokens"));
        assert!(!body.contains_key("max_retries"));
    }
    if model.starts_with("openai/gpt-oss") {
        assert_eq!(body["max_completion_tokens"], 7_u64);
        assert!(!body.contains_key("max_tokens"));
    }
}

async fn verify_reply(
    result: Result<VertexPartnerResult, VertexPartnerCompletionError>,
    route: VertexPartnerRoute,
    model: &str,
    kind: ReplyKind,
) {
    match kind {
        ReplyKind::Stream => verify_stream(result.unwrap(), model).await,
        ReplyKind::Chat => {
            let VertexPartnerResult::Chat(reply) = result.unwrap() else {
                panic!("a buffered partner returns a chat reply");
            };
            let encoded = serde_json::to_string(&reply).unwrap();
            assert!(encoded.contains("hello"));
        }
        ReplyKind::Failure => verify_failure(&execute_error(result.err().unwrap()), route),
    }
}

async fn verify_stream(reply: VertexPartnerResult, model: &str) {
    let VertexPartnerResult::Stream(mut stream) = reply else {
        panic!("the compatible partner returns a stream");
    };
    let chunks = timeout(EXCHANGE_TIMEOUT, async {
        let mut chunks = Vec::new();
        while let Some(chunk) = stream.next().await.unwrap() {
            assert!(matches!(chunk, Json::Object(_)));
            chunks.push(chunk);
        }
        chunks
    })
    .await
    .expect("the stream finishes");
    let encoded_chunk = serde_json::to_string(&chunks).expect("the stream chunks serialize");
    assert!(encoded_chunk.contains("hello"));
    if model.starts_with("meta/") || model.starts_with("openai/gpt-oss") {
        assert!(encoded_chunk.contains(r#""role":"assistant""#));
    }
}

fn verify_failure(error: &VertexAiError, route: VertexPartnerRoute) {
    assert_eq!(
        error.status_code,
        if route == VertexPartnerRoute::ModelGarden {
            500_u16
        } else {
            429_u16
        }
    );
    match route {
        VertexPartnerRoute::Gemma => assert_eq!(error.message, "Request failed: denied"),
        VertexPartnerRoute::CountTokens => assert_eq!(
            error.message,
            "Token counting request failed with status 429: denied"
        ),
        VertexPartnerRoute::ModelGarden => assert!(error.message.contains("denied")),
        VertexPartnerRoute::Partner => {
            assert_eq!(error.message, "denied");
        }
    }
}
