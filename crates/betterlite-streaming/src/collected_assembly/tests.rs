#![cfg(test)]

use betterlite_logging::verbose_hooks::{ConsoleSink as _, LoggerSink as _};
use betterlite_redact::structured::Payload;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;

use super::assemble_collected;
use super::counter::CollectedCounter;
use super::counter::count_messages;
use super::silent::{NoCosts, SilentConsole, SilentLogger, silent_hooks};
use crate::stream_chunk_shaping::records::JsonObject;
use crate::stream_usage_assembly::UsageTokenCounter as _;
use crate::stream_usage_assembly::wire::Usage;
use crate::streamed_response_assembly::cost::{CostInput, StreamCostCalculator as _};
use crate::streamed_response_assembly::records::Chunk;
use crate::streamed_response_assembly::response::{ChatResponse, Response};

const FIXED_NOW: i64 = 1_700_000_000;

const CONTENT_STREAM: &str = r#"[{"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1700000000, "model": "gpt-4o", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hello"}}]}, {"choices": [{"index": 0, "delta": {"content": " world"}}]}, {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}]"#;

fn chunks(source: &str) -> Vec<Chunk> {
    serde_json::from_str(source).expect("the fixture chunks parse")
}

fn messages() -> Vec<Message> {
    serde_json::from_str(r#"[{"role": "user", "content": "Hello"}]"#)
        .expect("the fixture messages parse")
}

fn counter() -> CollectedCounter {
    CollectedCounter::bundled().expect("the bundled cl100k vocabulary loads")
}

fn chat(response: Option<Response>) -> ChatResponse {
    let Some(Response::Chat(chat)) = response else {
        panic!("the collected chunks build a chat response");
    };
    *chat
}

#[test]
fn assemble_collected_builds_a_chat_response_in_one_poll() {
    let built = assemble_collected(&chunks(CONTENT_STREAM), &counter(), FIXED_NOW)
        .expect("the collected chunks assemble");
    let chat = chat(built);
    assert_eq!(chat.choices.len(), 1);
    assert_eq!(
        chat.choices[0].message.content.as_deref(),
        Some("Hello world")
    );
    assert_eq!(chat.usage.prompt_tokens, 10);
    assert_eq!(chat.usage.completion_tokens, 5);
    assert_eq!(chat.usage.total_tokens, 15);
}

#[test]
fn assemble_collected_answers_none_without_chunks() {
    let built = assemble_collected(&[], &counter(), FIXED_NOW).expect("no chunk is not an error");
    assert!(built.is_none());
}

#[tokio::test]
async fn the_bundled_counter_counts_text_with_cl100k() {
    let counter = counter();
    assert_eq!(counter.count_text("hello world").await.unwrap(), 2);
    assert_eq!(
        counter
            .count_response_text("gpt-4o", "hello world")
            .await
            .unwrap(),
        2
    );
}

#[test]
fn count_messages_counts_the_walk_and_the_priming_extra() {
    let counted = count_messages(&counter(), "gpt-4o", Some(&messages())).unwrap();
    assert_eq!(counted, 8);
}

#[test]
fn count_messages_without_messages_is_missing_input() {
    let counted = count_messages(&counter(), "gpt-4o", None);
    assert!(matches!(counted, Err(CountError::MissingInput)));
}

#[tokio::test]
async fn the_counter_trait_counts_messages_in_one_poll() {
    let counter = counter();
    let total = counter
        .count_messages("gpt-4o", Some(&messages()))
        .await
        .unwrap();
    assert_eq!(total, 8);
    let absent = counter.count_messages("gpt-4o", None).await;
    assert!(matches!(absent, Err(CountError::MissingInput)));
}

#[test]
fn the_silent_ports_accept_every_write_and_price_nothing() {
    let payload = Payload::Null;
    assert!(SilentLogger.debug(&payload));
    assert!(SilentLogger.info(&payload));
    assert!(SilentLogger.error(&payload));
    assert!(!SilentLogger.debug_enabled());
    assert!(SilentConsole.print(&payload));
    let usage = Usage::default();
    let hidden = JsonObject::new();
    let input = CostInput {
        model: "gpt-4o",
        usage: &usage,
        hidden_params: &hidden,
    };
    assert_eq!(NoCosts.completion_cost(&input, None), Ok(None));
    assert_eq!(
        NoCosts.prompt_completion_cost("gpt-4o", &usage),
        Ok((Decimal::ZERO, Decimal::ZERO))
    );
}

#[test]
fn the_silent_hooks_build_a_redactor() {
    let hooks = silent_hooks().expect("the log redactor builds");
    assert_eq!(hooks.set_verbose, Payload::Bool(false));
}
