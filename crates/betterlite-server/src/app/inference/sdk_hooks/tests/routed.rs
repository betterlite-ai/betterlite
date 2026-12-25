use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_generic::ports::{MessagesCall, MessagesCallAnswer};
use secrecy::SecretString;

use super::{MESSAGE, Script, install, json};
use crate::app::inference::router_calls::stream_facts::StreamFacts;
use crate::app::inference::sdk_hooks::routed::HookedMessagesCall;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const INPUT: &str = r#"{"request":{"model":"claude-3-haiku-20240307","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"tools":[{"name":"original","description":"a tool","input_schema":{"type":"object"}}]},"forwarded":{"is_async":true}}"#;

// what the router's attempt received: its tools, whether the key came through, and the async marker
struct Sent {
    tools: Option<Vec<Json>>,
    keyed: bool,
    is_async: Option<Json>,
}

// the router's attempt behind the wrapper: it records what it was sent, then answers the message or fails
struct Attempt {
    sent: Mutex<Vec<Sent>>,
    fails: bool,
}

#[async_trait]
impl MessagesCall for Attempt {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        self.sent.lock().unwrap().push(Sent {
            tools: input.request.tools.clone(),
            keyed: input.request.api_key.is_some(),
            is_async: input.forwarded.get("is_async").cloned(),
        });
        if self.fails {
            return Err(plain_error("the upstream refused the message"));
        }
        Ok(MessagesCallAnswer {
            answer: MessagesEntryResult::Response(json(MESSAGE)),
            source: Arc::new(StreamFacts {
                model: "claude-3-haiku-20240307".to_owned(),
            }),
        })
    }
}

fn attempt(fails: bool) -> Arc<Attempt> {
    Arc::new(Attempt {
        sent: Mutex::new(Vec::new()),
        fails,
    })
}

fn hooked(state: &ServerState, attempt: Arc<Attempt>) -> HookedMessagesCall {
    HookedMessagesCall {
        inner: attempt,
        callbacks: state.sdk_callbacks.clone(),
        logging: Arc::clone(&state.shared.proxy_logging),
    }
}

fn input() -> MessagesNativeCallInput {
    let mut input: MessagesNativeCallInput = serde_json::from_str(INPUT).unwrap();
    input.request.api_key = Some(SecretString::from("sk-upstream"));
    input
}

fn answered_text(answered: Result<MessagesCallAnswer, ErrorClass>) -> String {
    let Ok(MessagesCallAnswer {
        answer: MessagesEntryResult::Response(body),
        ..
    }) = answered
    else {
        panic!("the routed attempt answered no message");
    };
    serde_json::to_string(&body).unwrap()
}

#[tokio::test]
async fn messages_routed_hook_renames_the_sent_tool() {
    let state = state_for(&empty_config());
    install(&state, Script::Rename);
    let recorder = attempt(false);
    let answered = hooked(&state, Arc::clone(&recorder)).call(input()).await;
    assert!(answered_text(answered).contains("hello"));
    let sent = recorder.sent.lock().unwrap();
    let first = &sent[0];
    let tools = serde_json::to_string(&first.tools).unwrap();
    assert!(tools.contains("renamed"), "{tools}");
    assert!(!tools.contains("original"), "{tools}");
    assert!(first.keyed);
    assert_eq!(first.is_async, Some(Json::Bool(true)));
}

#[tokio::test]
async fn messages_routed_hook_error_skips_the_send() {
    let state = state_for(&empty_config());
    let hook = install(&state, Script::Refuse);
    let recorder = attempt(false);
    let answered = hooked(&state, Arc::clone(&recorder)).call(input()).await;
    let Err(class) = answered else {
        panic!("the refused attempt answered");
    };
    assert!(class_message(&class).contains("refused by the hook"));
    assert!(recorder.sent.lock().unwrap().is_empty());
    assert_eq!(hook.failures.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn messages_routed_failure_hook_keeps_the_error() {
    let state = state_for(&empty_config());
    let hook = install(&state, Script::Listen);
    let answered = hooked(&state, attempt(true)).call(input()).await;
    let Err(class) = answered else {
        panic!("the failed attempt answered");
    };
    assert!(class_message(&class).contains("the upstream refused the message"));
    assert_eq!(hook.failures.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn messages_routed_success_hook_replaces_the_answer() {
    let state = state_for(&empty_config());
    install(&state, Script::Replace);
    let answered = hooked(&state, attempt(false)).call(input()).await;
    assert!(answered_text(answered).contains("hooked"));
}

#[tokio::test]
async fn empty_messages_routed_input_goes_out_unchanged() {
    let state = state_for(&empty_config());
    let recorder = attempt(false);
    let answered = hooked(&state, Arc::clone(&recorder)).call(input()).await;
    assert!(answered_text(answered).contains("hello"));
    let sent = recorder.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let first = &sent[0];
    let tools = serde_json::to_string(&first.tools).unwrap();
    assert!(tools.contains("original"), "{tools}");
    assert!(first.keyed);
}
