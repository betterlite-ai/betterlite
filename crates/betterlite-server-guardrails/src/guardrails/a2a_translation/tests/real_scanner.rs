use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_guardrails::generic_guardrail_api::contract::{
    GENERIC_GUARDRAIL_NAME, GenericApiGuardrail,
};
use betterlite_guardrails::generic_guardrail_api::{DEFAULT_TIMEOUT, GenericGuardrailAPI};
use betterlite_guardrails::generic_guardrail_contracts::GenericGuardrailAPISettings;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use tokio::task::JoinSet;

use super::support::{body, value};
use crate::guardrails::a2a_translation::A2aTranslationError;
use crate::guardrails::a2a_translation::input::process_input_messages;
use crate::guardrails::a2a_translation::stream::process_streaming_response;

// an A2A message has parts and no content, which LiteLLM's GenericGuardrailAPIRequest rejects as a chat message
const MESSAGE: &str = r#"{"model":"a2a_agent/oracle-agent","params":{"message":{"kind":"message","messageId":"msg-1","role":"user","parts":[{"kind":"text","text":"My SSN is 123-45-6789."},{"kind":"data","data":{"ticket":"7"}}]}}}"#;
const SENT_MESSAGES: &str = r#"[{"role":"user","kind":"message","messageId":"msg-1","parts":[{"kind":"text","text":"My SSN is 123-45-6789."},{"kind":"data","data":{"ticket":"7"}}]}]"#;
const SCAN_LINE: &str = "POST /beta/litellm_basic_guardrail_api ";
const WORKING: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"kind":"status-update","taskId":"task-1","contextId":"ctx-1","status":{"state":"working","message":{"kind":"message","role":"agent","messageId":"status-1","parts":[{"kind":"text","text":"Call Ana "}]}},"final":false}}"#;
const ARTIFACT: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"kind":"artifact-update","taskId":"task-1","contextId":"ctx-1","artifact":{"artifactId":"artifact-1","parts":[{"kind":"text","text":"at 555-0100."},{"kind":"data","data":{"ticket":"7"}}]},"append":false,"lastChunk":false}}"#;
const COMPLETED: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"kind":"status-update","taskId":"task-1","contextId":"ctx-1","status":{"state":"completed"},"final":true}}"#;

fn scanner(address: SocketAddr) -> GenericApiGuardrail {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let outbound = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    GenericApiGuardrail {
        generic: GenericGuardrailAPI {
            api_key: None,
            api_base: format!("http://{address}/beta/litellm_basic_guardrail_api"),
            headers: BTreeMap::new(),
            settings: GenericGuardrailAPISettings::from_optional(None),
            provider_params: BTreeMap::new(),
            client: outbound.client,
            timeout: DEFAULT_TIMEOUT,
        },
        extra_headers: Vec::new(),
        guardrail_name: Some("agent-scan".to_owned()),
    }
}

#[tokio::test]
async fn pre_call_sends_an_a2a_message_without_content_and_writes_the_rewrite() {
    let headers = [("content-type", "application/json")];
    let answer = r#"{"action":"GUARDRAIL_INTERVENED","texts":["My SSN is [SSN]."]}"#;
    let upstream = serve(reply("200 OK", &headers, answer), Duration::ZERO).unwrap();
    let mut data = body(MESSAGE);
    process_input_messages(&mut data, &scanner(upstream.address), None)
        .await
        .unwrap();
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || upstream.finish());
    let request = finishing.join_next().await.unwrap().unwrap().unwrap();
    assert!(request.line.starts_with(SCAN_LINE), "{}", request.line);
    let sent = body(&request.body);
    assert_eq!(sent.get("structured_messages"), Some(&value(SENT_MESSAGES)));
    assert_eq!(
        sent.get("texts"),
        Some(&value(r#"["My SSN is 123-45-6789."]"#))
    );
    let rewritten = MESSAGE.replace("123-45-6789", "[SSN]");
    assert_eq!(data, body(&rewritten));
}

#[tokio::test]
async fn pre_call_blocks_an_a2a_message_without_content() {
    let headers = [("content-type", "application/json")];
    let answer = r#"{"action":"BLOCKED","blocked_reason":"credential request"}"#;
    let upstream = serve(reply("200 OK", &headers, answer), Duration::ZERO).unwrap();
    let mut data = body(MESSAGE);
    let error = process_input_messages(&mut data, &scanner(upstream.address), None)
        .await
        .unwrap_err();
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || upstream.finish());
    let request = finishing.join_next().await.unwrap().unwrap().unwrap();
    assert!(request.line.starts_with(SCAN_LINE), "{}", request.line);
    let blocked = GuardrailFailure::GuardrailRaised {
        guardrail_name: Some(GENERIC_GUARDRAIL_NAME.to_owned()),
        message: "credential request".to_owned(),
        wrap_default_message: false,
        status_code: 400,
        blocked_content: true,
    };
    match error {
        A2aTranslationError::Guardrail(returned) => assert_eq!(returned, blocked),
        A2aTranslationError::Text(_) | A2aTranslationError::Json { .. } => {
            panic!("unexpected error {error:?}")
        }
    }
    assert_eq!(data, body(MESSAGE));
}

// the HTTP stream wrapper has already sent the original events when this rewrite runs, so only the translation boundary shows it
#[tokio::test]
async fn stream_rewrite_puts_the_scanned_text_in_the_first_update_and_clears_the_rest() {
    let headers = [("content-type", "application/json")];
    let answer = r#"{"action":"GUARDRAIL_INTERVENED","texts":["Call [NAME] at [PHONE]."]}"#;
    let upstream = serve(reply("200 OK", &headers, answer), Duration::ZERO).unwrap();
    let mut responses = [WORKING, ARTIFACT, COMPLETED].map(|event| StreamItem::Json(value(event)));
    process_streaming_response(&mut responses, &scanner(upstream.address), None, None, None)
        .await
        .unwrap();
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || upstream.finish());
    let request = finishing.join_next().await.unwrap().unwrap().unwrap();
    assert!(request.line.starts_with(SCAN_LINE), "{}", request.line);
    let sent = body(&request.body);
    assert_eq!(
        sent.get("texts"),
        Some(&value(r#"["Call Ana at 555-0100."]"#))
    );
    let rewritten = [
        WORKING.replace("Call Ana ", "Call [NAME] at [PHONE]."),
        ARTIFACT.replace("at 555-0100.", ""),
        COMPLETED.to_owned(),
    ];
    assert_eq!(
        responses,
        rewritten.map(|event| StreamItem::Json(value(&event)))
    );
}
