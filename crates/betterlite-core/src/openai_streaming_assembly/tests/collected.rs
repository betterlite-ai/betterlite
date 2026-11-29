use betterlite_azure::passthrough::logging::ChatStreamAssembly as _;
use betterlite_openai::openai_base_config::Object;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;

use super::super::RelayTokenCounter;
use super::super::collected::CollectedChatAssembly;
use super::{MODEL, content_chunks, messages};

fn bundled() -> CollectedCounter {
    CollectedCounter::bundled().expect("the bundled cl100k_base vocabulary loads")
}

fn objects(raw: &str) -> Vec<Object> {
    serde_json::from_str(raw).expect("the fixture is a JSON message array")
}

#[test]
fn collected_chat_assembly_counts_prompt_tokens_from_the_messages() {
    let chunks = content_chunks();
    let assembly = CollectedChatAssembly { counter: bundled() };
    let relayed = objects(r#"[{"role":"user","content":"Hello"}]"#);
    let assembled = assembly
        .complete_streaming_response(&chunks, MODEL, Some(&relayed))
        .expect("the relayed chunks build a chat response");
    let choice = assembled
        .get("choices")
        .and_then(|value| value.get(0_usize))
        .expect("one choice");
    assert_eq!(
        choice
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(|content| content.as_str()),
        Some("Hello world")
    );
    assert_eq!(
        choice
            .get("finish_reason")
            .and_then(|reason| reason.as_str()),
        Some("stop")
    );
    let usage = assembled.get("usage").expect("the response reports usage");
    assert_eq!(
        usage.get("prompt_tokens").and_then(|value| value.as_i64()),
        Some(8)
    );
    assert_eq!(
        usage
            .get("completion_tokens")
            .and_then(|value| value.as_i64()),
        Some(2)
    );
    assert_eq!(
        usage.get("total_tokens").and_then(|value| value.as_i64()),
        Some(10)
    );
}

#[test]
fn collected_counter_counts_messages_in_one_poll() {
    let counter = bundled();
    let typed = messages(r#"[{"role":"user","content":"Hello"}]"#);
    let tokens = RelayTokenCounter::count_messages(&counter, MODEL, &typed);
    assert_eq!(tokens.ok(), Some(8));
}

#[test]
fn collected_counter_counts_text_through_the_engine() {
    let counter = bundled();
    assert_eq!(
        RelayTokenCounter::count_text(&counter, "hello world").ok(),
        Some(2)
    );
    assert_eq!(
        RelayTokenCounter::count_response_text(&counter, MODEL, "Hello world").ok(),
        Some(2)
    );
}

#[test]
fn collected_chat_assembly_answers_none_without_a_usable_chunk() {
    let assembly = CollectedChatAssembly { counter: bundled() };
    let chunks = vec![String::from("data: [DONE]")];
    assert!(
        assembly
            .complete_streaming_response(&chunks, MODEL, None)
            .is_none()
    );
}
