#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::usage_sum::Usage;
use betterlite_vertex::gemini_candidates::choice::{Choice, Choices, Message, Role};
use betterlite_vertex::gemini_response::complete::{CompleteMetadata, CompleteResponse};

use crate::vertex_dispatch::body;

fn response() -> CompleteResponse {
    CompleteResponse {
        id: String::from("chatcmpl-1"),
        model: String::from("gemini-2.5-flash"),
        choices: Choices::Complete(vec![Choice {
            index: 0,
            finish_reason: "stop",
            message: Message {
                role: Role::Assistant,
                content: Some(String::from("hi")),
                reasoning_content: None,
                thinking_blocks: None,
                tool_calls: None,
                function_call: None,
                images: None,
                audio: None,
                annotations: None,
                provider_specific_fields: None,
            },
            logprobs: None,
            native_finish_reason: Some(String::from("STOP")),
        }]),
        usage: Usage {
            prompt_tokens: 3,
            completion_tokens: 2,
            total_tokens: 5,
            prompt_tokens_details: None,
            completion_tokens_details: None,
            numeric_extras: BTreeMap::new(),
        },
        metadata: Some(CompleteMetadata {
            grounding_metadata: vec![Json::Text(String::from("grounded"))],
            url_context_metadata: Vec::new(),
            safety_results: Vec::new(),
            citation_metadata: Vec::new(),
        }),
        provider_specific_fields: None,
        service_tier: Some(String::from("standard")),
    }
}

// LiteLLM's ModelResponse dump: the choice, its native finish reason, the usage and the grounding lists
#[test]
fn a_buffered_gemini_answer_writes_the_model_response() {
    let body = body::complete(&response()).expect("the body writes");
    let text = String::from_utf8(body).expect("the body is text");
    assert!(text.contains("\"object\":\"chat.completion\""));
    assert!(text.contains("\"content\":\"hi\""));
    assert!(text.contains("\"native_finish_reason\":\"STOP\""));
    assert!(text.contains("\"completion_tokens\":2"));
    assert!(text.contains("\"vertex_ai_grounding_metadata\":[\"grounded\"]"));
    assert!(text.contains("\"service_tier\":\"standard\""));
}
