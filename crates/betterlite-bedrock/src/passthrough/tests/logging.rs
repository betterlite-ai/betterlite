#![cfg(test)]
use super::super::chat_config::PassthroughChatConfig;
use super::super::collector::{StreamLogAssembler as _, decoder_box, decoder_selection};
use super::super::native_reply::PassthroughReplyTransform;
use super::super::reply::{LOGGED_MESSAGES, NativeReplyRequest, NativeReplyTransform as _};
use super::super::stream_log::PassthroughStreamAssembler;
use super::{
    StateLogging, TestLogging, clock, counter, decode_chunk, field, json, message_of, number_field,
    object, redactor, text_field,
};
use crate::converse_usage::transform::ReasoningTokenCounter as _;
use crate::pegasus::counter::TokenCounter as _;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::Object;
use betterlite_streaming::stream_base_assembly::provider_metadata::ChatConfigSelection as _;
const CONVERSE_BODY: &str = r#"{"output":{"message":{"role":"assistant","content":[{"text":"Hello!"}]}},"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":5,"totalTokens":15}}"#;
const INVOKE_BODY: &str = r#"{"id":"msg_bdrk_01","model":"claude-plain","type":"message","role":"assistant","content":[{"type":"text","text":"hi there"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}"#;
const MANTLE_BODY: &str = r#"{"id":"chatcmpl-mantle","object":"chat.completion","created":1700000000,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"hello from mantle"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const QWEN3_BODY: &str = r#"{"generation":"<|im_start|>assistant\nhello there<|im_end|>","usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#;
const QWEN2_BODY: &str =
    r#"{"text":"plain answer","usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
const MOONSHOT_BODY: &str = r#"{"id":"chatcmpl-kimi","object":"chat.completion","created":1700000000,"model":"kimi","choices":[{"index":0,"message":{"role":"assistant","content":"<reasoning>think</reasoning>answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const DEEPSEEK_BODY: &str = r#"{"generation":"thinking</think>answer"}"#;
const CONVERSE_EVENTS: [&str; 4] = [
    r#"{"contentBlockIndex":0,"delta":{"text":"Hello"}}"#,
    r#"{"contentBlockIndex":0,"delta":{"text":"!"}}"#,
    r#"{"stopReason":"end_turn"}"#,
    r#"{"metrics":{"latencyMs":3},"usage":{"inputTokens":10,"outputTokens":5,"totalTokens":15}}"#,
];
fn transform() -> PassthroughReplyTransform {
    PassthroughReplyTransform {
        redactor: redactor(),
        counter: counter(),
    }
}
fn reply_request<'request>(
    tag: ChatConfigTag,
    model: &'request str,
    body: &'request [u8],
    data: &'request Object,
    empty: &'request Object,
) -> NativeReplyRequest<'request> {
    NativeReplyRequest {
        tag,
        model,
        custom_llm_provider: "bedrock",
        status_code: 200,
        body,
        headers: &[],
        request_data: data,
        messages: &LOGGED_MESSAGES,
        optional_params: empty,
        litellm_params: empty,
        api_key: "",
    }
}
#[tokio::test]
async fn the_collected_counter_counts_its_inputs() {
    let tokens = counter();
    assert!(tokens.count_text("hello world").await.unwrap() > 1);
    assert!(tokens.count_reasoning_tokens("hello world").unwrap() > 1);
    assert!(tokens.count_messages(&[]).await.unwrap() > 1);
}
#[test]
fn chat_config_selects_converse_for_a_converse_model() {
    let selector = PassthroughChatConfig;
    let tag = selector
        .select_chat_config(
            "converse/anthropic.claude-3-5-sonnet-20240620-v1:0",
            ProviderId::Bedrock,
        )
        .unwrap();
    assert_eq!(
        tag,
        Some(ChatConfigTag::Bedrock(BedrockChatConfigTag::Converse))
    );
    let other = selector
        .select_chat_config("converse/anthropic.claude-3", ProviderId::Openai)
        .unwrap();
    assert_eq!(other, None);
    let unprefixed = selector
        .select_chat_config("anthropic.claude-3", ProviderId::Bedrock)
        .unwrap();
    assert_eq!(unprefixed, None);
}
#[test]
fn chat_config_selects_the_invoke_provider_config() {
    let selector = PassthroughChatConfig;
    let claude = selector
        .select_chat_config(
            "invoke/anthropic.claude-3-5-sonnet-20240620-v1:0",
            ProviderId::Bedrock,
        )
        .unwrap();
    assert_eq!(
        claude,
        Some(ChatConfigTag::Bedrock(
            BedrockChatConfigTag::AnthropicClaude
        ))
    );
    let llama = selector
        .select_chat_config("invoke/meta.llama3-8b-instruct-v1:0", ProviderId::Bedrock)
        .unwrap();
    assert_eq!(
        llama,
        Some(ChatConfigTag::Bedrock(BedrockChatConfigTag::Llama))
    );
}
#[test]
fn chat_config_answers_mantle_chat_for_bedrock_mantle() {
    let selector = PassthroughChatConfig;
    let tag = selector
        .select_chat_config("mantle/m", ProviderId::BedrockMantle)
        .unwrap();
    assert_eq!(tag, Some(ChatConfigTag::BedrockMantleChat));
}
#[test]
fn reply_transform_logs_a_converse_reply() {
    let mut logging = StateLogging::new(&redactor());
    let data = object(r#"{"stream":false}"#);
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Converse),
        "anthropic.claude-3",
        CONVERSE_BODY.as_bytes(),
        &data,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    assert_eq!(text_field(&logged, "model"), "anthropic.claude-3");
    assert!(text_field(&logged, "id").starts_with("chatcmpl-"));
    assert_eq!(text_field(&message_of(&logged), "content"), "Hello!");
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 10);
    assert_eq!(number_field(usage, "completion_tokens"), 5);
    assert_eq!(
        logging.state.model_call_details.get("original_response"),
        Some(&Json::Text(String::from(CONVERSE_BODY)))
    );
    assert_eq!(
        logging.state.model_call_details.get("input"),
        Some(&json(
            r#"[{"role":"user","content":"no-message-pass-through-endpoint"}]"#
        ))
    );
}
#[test]
fn reply_transform_logs_an_invoke_anthropic_reply() {
    let mut logging = StateLogging::new(&redactor());
    let data = object(r#"{"input":"hi"}"#);
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::AnthropicClaude),
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        INVOKE_BODY.as_bytes(),
        &data,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    assert_eq!(text_field(&message_of(&logged), "content"), "hi there");
    assert!(text_field(&logged, "id").starts_with("chatcmpl-"));
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 10);
    assert_eq!(number_field(usage, "completion_tokens"), 5);
    assert_eq!(
        logging.state.model_call_details.get("original_response"),
        Some(&Json::Text(String::from(INVOKE_BODY)))
    );
}
#[test]
fn reply_transform_logs_a_mantle_chat_reply() {
    let mut logging = StateLogging::new(&redactor());
    let data = object(r#"{"stream":false}"#);
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::BedrockMantleChat,
        "m",
        MANTLE_BODY.as_bytes(),
        &data,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    assert_eq!(
        text_field(&message_of(&logged), "content"),
        "hello from mantle"
    );
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 3);
    assert_eq!(number_field(usage, "completion_tokens"), 2);
}
#[test]
fn reply_transform_logs_a_qwen3_generation() {
    let mut logging = StateLogging::new(&redactor());
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Qwen3),
        "qwen.qwen3-32b-v1:0",
        QWEN3_BODY.as_bytes(),
        &empty,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    let message = message_of(&logged);
    assert_eq!(text_field(&message, "content"), "hello there");
    let Json::List(choices) = field(&logged, "choices") else {
        panic!("the logged reply carries choices");
    };
    assert_eq!(text_field(&choices[0], "finish_reason"), "stop");
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 4);
    assert_eq!(number_field(usage, "completion_tokens"), 2);
    assert_eq!(number_field(usage, "total_tokens"), 6);
}
#[test]
fn reply_transform_logs_a_qwen2_text() {
    let mut logging = StateLogging::new(&redactor());
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Qwen2),
        "qwen.qwen2-72b-instruct-v1:0",
        QWEN2_BODY.as_bytes(),
        &empty,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    let message = message_of(&logged);
    assert_eq!(text_field(&message, "content"), "plain answer");
    let Json::List(choices) = field(&logged, "choices") else {
        panic!("the logged reply carries choices");
    };
    assert_eq!(text_field(&choices[0], "finish_reason"), "stop");
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 3);
    assert_eq!(number_field(usage, "completion_tokens"), 1);
    assert_eq!(number_field(usage, "total_tokens"), 4);
}
#[test]
fn reply_transform_logs_a_moonshot_reply() {
    let mut logging = StateLogging::new(&redactor());
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Moonshot),
        "moonshot.kimi-k2-thinking-v1:0",
        MOONSHOT_BODY.as_bytes(),
        &empty,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    let message = message_of(&logged);
    assert_eq!(text_field(&message, "content"), "answer");
    assert_eq!(text_field(&message, "reasoning_content"), "think");
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 5);
    assert_eq!(number_field(usage, "completion_tokens"), 2);
}
#[test]
fn reply_transform_logs_a_deepseek_r1_reply() {
    let mut logging = StateLogging::new(&redactor());
    let data = object(r#"{"prompt":"solve <think>"}"#);
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::DeepSeekR1),
        "deepseek_r1.deepseek-r1-v1:0",
        DEEPSEEK_BODY.as_bytes(),
        &data,
        &empty,
    );
    let logged = transform()
        .transform_logged(&request, &mut logging)
        .unwrap();
    let message = message_of(&logged);
    assert_eq!(text_field(&message, "content"), "answer");
    let provider_fields = field(&message, "provider_specific_fields");
    assert_eq!(text_field(provider_fields, "reasoning_content"), "thinking");
}
#[test]
fn reply_transform_without_a_logging_state_logs_nothing() {
    let data = object(r#"{"stream":false}"#);
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Converse),
        "anthropic.claude-3",
        CONVERSE_BODY.as_bytes(),
        &data,
        &empty,
    );
    let failure = transform()
        .transform_logged(&request, &mut TestLogging)
        .unwrap_err();
    assert_eq!(failure.status_code, 500);
    assert_eq!(
        failure.message,
        "the Bedrock reply could not be logged: the logging object carries no state"
    );
}
#[test]
fn reply_transform_without_a_logging_object_logs_nothing() {
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Converse),
        "anthropic.claude-3",
        CONVERSE_BODY.as_bytes(),
        &empty,
        &empty,
    );
    let failure = transform().transform(&request).unwrap_err();
    assert_eq!(failure.status_code, 500);
    assert_eq!(
        failure.message,
        "the Bedrock reply could not be logged: the reply route carried no logging object"
    );
}
#[test]
fn reply_transform_refuses_a_config_that_cannot_log() {
    let empty = Object::new();
    let request = reply_request(
        ChatConfigTag::Bedrock(BedrockChatConfigTag::Mantle),
        "anthropic.claude-3",
        CONVERSE_BODY.as_bytes(),
        &empty,
        &empty,
    );
    let failure = transform()
        .transform_logged(&request, &mut StateLogging::new(&redactor()))
        .unwrap_err();
    assert!(failure.message.contains("AmazonMantleConfig"));
}
#[test]
fn stream_assembler_builds_one_response_from_converse_chunks() {
    let mut decoder = decoder_box(decoder_selection(
        "anthropic.claude-3",
        "model/anthropic.claude-3/converse-stream",
        clock(),
    ))
    .expect("the converse endpoint has a decoder");
    let [hello, bang, stop, usage_event] = CONVERSE_EVENTS;
    let chunks = [
        *decode_chunk(decoder.as_mut(), hello),
        *decode_chunk(decoder.as_mut(), bang),
        *decode_chunk(decoder.as_mut(), stop),
        *decode_chunk(decoder.as_mut(), usage_event),
    ];
    let assembler = PassthroughStreamAssembler { counter: counter() };
    let logged = assembler
        .assemble(&chunks, &mut TestLogging)
        .expect("the collected converse chunks build a response");
    let Json::Object(body) = &logged else {
        panic!("the assembled response is an object");
    };
    assert!(body.contains_key("_hidden_params"));
    assert!(!body.contains_key("hidden_params"));
    assert_eq!(text_field(&logged, "model"), "anthropic.claude-3");
    assert_eq!(text_field(&message_of(&logged), "content"), "Hello!");
    let usage = field(&logged, "usage");
    assert_eq!(number_field(usage, "prompt_tokens"), 10);
    assert_eq!(number_field(usage, "completion_tokens"), 5);
}
