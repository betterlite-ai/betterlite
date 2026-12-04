#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_vertex::model_policy::error::VertexAiError;
use tokio::time::timeout;

use super::success::invoke;
use super::{EXCHANGE_TIMEOUT, object, routed};
use crate::vertex_partner_dispatch::{VertexPartnerInput, VertexPartnerResult, VertexPartnerRoute};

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
    let (result, received) = invoke(outgoing, response_body(model, kind).to_owned(), status).await;
    verify_reply(result, route, model, kind).await;
    verify_wire(&received, model);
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

fn verify_wire(request: &str, model: &str) {
    assert!(request.starts_with("POST "));
    assert!(request.contains("HTTP/1.1"));
    assert!(request.contains(&format!("POST /vertex/{model}")));
    if model.starts_with("mistral") || model.starts_with("jamba") {
        assert!(request.starts_with(&format!("POST /vertex/{model} HTTP/1.1")));
    }
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer partner-token")
    );
    verify_body(request, model);
    if model.starts_with("mistral")
        || model.starts_with("jamba")
        || model.starts_with("codestral")
        || model.starts_with("openai/")
    {
        assert!(!request.contains("x-deployment-only"));
    }
}

fn verify_body(request: &str, model: &str) {
    if model.starts_with("gemma/") {
        assert!(request.contains(r#""@requestFormat":"chatCompletions""#));
    } else if model.starts_with("claude-") {
        assert!(request.contains(r#""anthropic_version":"vertex-2023-10-16""#));
        assert!(!request.contains(r#""is_vertex_request""#));
    } else {
        assert!(request.contains(&format!(r#""model":"{model}""#)));
    }
    if model.starts_with("meta/") && !request.contains(r#""stream":true""#) {
        assert!(request.contains(r#""max_tokens":7""#));
        assert!(!request.contains("max_completion_tokens"));
        assert!(!request.contains("max_retries"));
    }
}

async fn verify_reply(
    result: Result<VertexPartnerResult, VertexAiError>,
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
        ReplyKind::Failure => verify_failure(&result.err().unwrap(), route),
    }
}

async fn verify_stream(reply: VertexPartnerResult, model: &str) {
    let VertexPartnerResult::Stream(mut stream) = reply else {
        panic!("the compatible partner returns a stream");
    };
    let chunk = timeout(EXCHANGE_TIMEOUT, stream.next())
        .await
        .expect("the stream yields a chunk")
        .expect("the stream chunk is valid");
    assert!(matches!(chunk, Some(Json::Object(_))));
    let encoded_chunk = serde_json::to_string(&chunk).expect("the stream chunk serializes");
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
