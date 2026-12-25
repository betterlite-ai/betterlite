#![cfg(test)]

use super::{catalog, chat_operation, deployment, embedding_operation};
use crate::compatible_providers::Compatible;
use crate::compatible_providers::dispatch::Context;
use crate::compatible_providers_m_z::ChatCall;
use crate::model_hub_dispatch::CustomPromptTable;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::provider::Adapter as _;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Headers;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::future::ready;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

type Call<'call> = ChatCall<'call, u8, u8, u8, u8>;

fn fixture(prompts: &CustomPromptTable, stream: bool) -> Call<'_> {
    let selected = deployment(
        "litellm_settings:\n  headers: {x-origin: global}\n",
        &[],
        r#"{"model":"test-model","api_key":"explicit","timeout":12}"#,
    );
    let chat = Box::new(chat_operation(
        &selected,
        r#"{"messages":[{"role":"user","content":"hello"}]}"#,
    ));
    ChatCall {
        context: Context {
            operation: if stream {
                OperationRequest::Stream(chat)
            } else {
                OperationRequest::Chat(chat)
            },
            deployment: selected,
            catalog: catalog(),
            client: Some(1),
            shared_session: Some(2),
            provider_config: Some(ChatConfigTag::Maritalk),
            headers: Headers::new(),
            acompletion: true,
        },
        encoding: 3,
        logger_fn: Some(4),
        custom_prompt_dict: Some(prompts),
    }
}

#[rstest]
#[case::buffered((false, false))]
#[case::asynchronous((false, true))]
#[case::stream((true, false))]
#[case::async_stream((true, true))]
#[tokio::test]
async fn nadir_posts_the_original_handle_before_polling(#[case] mode: (bool, bool)) {
    let (stream, asynchronous) = mode;
    let adapter = Compatible::from_slug("nadir").unwrap();
    let prompts = CustomPromptTable::new();
    let mut call = fixture(&prompts, stream);
    call.context.acompletion = asynchronous;
    let mut recorded = None;
    let pending = adapter
        .dispatch_chat(
            call,
            |provider, sent, prepared| {
                assert_eq!(provider, adapter.provider);
                assert_eq!(sent.context.acompletion, asynchronous);
                assert_nadir(sent, prepared, stream);
                Ok(Arc::new(ready(42_u8)))
            },
            |messages, key, response| {
                assert_eq!(
                    messages,
                    serde_json::from_str::<Vec<ChatMessage>>(
                        r#"[{"role":"user","content":"hello"}]"#
                    )
                    .unwrap()
                );
                assert_eq!(key.unwrap().expose_secret(), "explicit");
                recorded = Some(Arc::clone(response));
            },
        )
        .unwrap();
    assert!(Arc::ptr_eq(&recorded.unwrap(), &pending));
    assert_eq!(Arc::try_unwrap(pending).unwrap().await, 42_u8);
}

fn assert_nadir(call: &Call<'_>, prepared: PreparedRequest, stream: bool) {
    let context = &call.context;
    assert_eq!(context.client, Some(1));
    assert_eq!(context.shared_session, Some(2));
    assert_eq!(context.provider_config, None);
    assert_eq!(context.headers["x-origin"], "global");
    assert_eq!(context.deployment.api_base, "https://api.getnadir.com/v1");
    assert_eq!(call.encoding, 3);
    assert!(call.custom_prompt_dict.is_none());
    assert!(call.logger_fn.is_none());
    assert_eq!(matches!(&prepared, PreparedRequest::Stream(_)), stream);
    let (PreparedRequest::Chat(chat) | PreparedRequest::Stream(chat)) = prepared else {
        panic!("expected chat");
    };
    assert_eq!(chat.http.deadline, Duration::from_secs(12));
    assert_eq!(chat.http.headers["x-origin"], "global");
}

#[rstest]
#[case::nadir("nadir")]
#[case::ovhcloud("ovhcloud")]
fn native_context_headers_reach_the_http_handler(#[case] slug: &str) {
    let adapter = Compatible::from_slug(slug).unwrap();
    let prompts = CustomPromptTable::new();
    let mut call = fixture(&prompts, false);
    call.context
        .headers
        .insert(String::from("x-origin"), String::from("local"));
    let mut posted = false;
    adapter
        .dispatch_chat(
            call,
            |provider, sent, prepared| {
                assert_eq!(provider, adapter.provider);
                assert_eq!(sent.context.client, Some(1));
                assert_eq!(sent.context.headers["x-origin"], "local");
                if slug == "ovhcloud" {
                    assert_eq!(
                        sent.context.provider_config,
                        Some(ChatConfigTag::OvhCloudChat)
                    );
                    assert_eq!(sent.context.shared_session, None);
                    assert!(sent.context.acompletion);
                    assert_eq!(
                        sent.context.deployment.api_base,
                        "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1"
                    );
                }
                let PreparedRequest::Chat(chat) = prepared else {
                    panic!("expected buffered chat");
                };
                assert_eq!(chat.http.headers["x-origin"], "local");
                Ok(())
            },
            |_, _, ()| posted = true,
        )
        .unwrap();
    assert_eq!(posted, slug == "nadir");
}

#[rstest]
#[case::explicit(
    "https://custom.test/v1",
    "https://common.test/v1",
    "https://custom.test/v1"
)]
#[case::common("", "https://common.test/v1", "https://common.test/v1")]
#[case::empty_common("", "", "https://api.getnadir.com/v1")]
fn nadir_dispatch_selects_the_base_without_a_credential_step(
    #[case] passed: &str,
    #[case] common: &str,
    #[case] expected: &str,
) {
    let adapter = Compatible::from_slug("nadir").unwrap();
    let prompts = CustomPromptTable::new();
    let mut call = fixture(&prompts, false);
    call.context.deployment = deployment(
        &format!("litellm_settings:\n  api_base: '{common}'\n"),
        &[("NADIR_API_BASE", "https://startup.test")],
        r#"{"model":"test-model","api_key":"explicit"}"#,
    );
    call.context.deployment.api_base = String::from(passed);
    adapter
        .dispatch_chat(
            call,
            |_, sent, prepared| {
                assert_eq!(sent.context.deployment.api_base, expected);
                let PreparedRequest::Chat(chat) = prepared else {
                    panic!("expected chat");
                };
                assert_eq!(
                    chat.http.url.as_str(),
                    format!("{expected}/chat/completions")
                );
                assert_eq!(sent.context.deployment.endpoint, chat.http.url);
                Ok(())
            },
            |_, _, ()| {},
        )
        .unwrap();
}

#[test]
fn maritalk_forwards_prompt_logger_and_encoding_without_post_call() {
    let adapter = Compatible::from_slug("maritalk").unwrap();
    let prompts = CustomPromptTable::new();
    let mut call = fixture(&prompts, false);
    call.context
        .headers
        .insert(String::from("x-origin"), String::from("local"));
    let result = adapter
        .dispatch_chat(
            call,
            |provider, sent, prepared| {
                assert_eq!(provider, adapter.provider);
                assert!(ptr::eq(
                    sent.custom_prompt_dict.unwrap(),
                    &raw const prompts
                ));
                assert_eq!(sent.logger_fn, Some(4));
                assert_eq!(sent.encoding, 3);
                assert!(sent.context.headers.is_empty());
                assert!(sent.context.client.is_none());
                assert!(sent.context.shared_session.is_none());
                assert!(sent.context.provider_config.is_none());
                assert!(!sent.context.acompletion);
                assert_eq!(
                    sent.context.deployment.api_base,
                    "https://chat.maritaca.ai/api"
                );
                assert!(matches!(prepared, PreparedRequest::Chat(_)));
                Ok(7_u8)
            },
            |_, _, _| panic!("unexpected post_call"),
        )
        .unwrap();
    assert_eq!(result, 7);
}

#[test]
fn nadir_does_not_post_if_the_handler_failed_to_return() {
    let adapter = Compatible::from_slug("nadir").unwrap();
    let result = adapter.dispatch_chat(
        fixture(&CustomPromptTable::new(), false),
        |_, _, _| Err::<(), _>(OperationError::Timeout),
        |_, _, ()| panic!("unexpected post_call"),
    );
    assert!(matches!(result, Err(OperationError::Timeout)));
}

#[test]
fn rejects_an_unrelated_provider_before_starting_the_chat() {
    let adapter = Compatible::from_slug("moonshot").unwrap();
    let result = adapter.dispatch_chat(
        fixture(&CustomPromptTable::new(), false),
        |_, _, _| Ok(()),
        |_, _, ()| panic!("unexpected post_call"),
    );
    assert!(
        matches!(result, Err(OperationError::UnknownProvider { provider }) if provider == "moonshot")
    );
}

#[test]
fn rejects_a_non_chat_call_before_dispatch() {
    let adapter = Compatible::from_slug("nadir").unwrap();
    let prompts = CustomPromptTable::new();
    let mut call = fixture(&prompts, false);
    call.context.operation = OperationRequest::Embedding(Box::new(embedding_operation(
        &call.context.deployment,
        r#"{"model":"test-model","input":"hello"}"#,
    )));
    let result = adapter.dispatch_chat(
        call,
        |_, _, _| Ok(()),
        |_, _, ()| panic!("unexpected post_call"),
    );
    assert!(
        matches!(result, Err(OperationError::UnsupportedOperation { provider, operation }) if provider == "nadir" && operation == "chat")
    );
}
