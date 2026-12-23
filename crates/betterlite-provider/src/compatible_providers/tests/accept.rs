#![cfg(test)]

use super::super::Compatible;
use super::bindings::deployment;
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest};
use crate::provider::Adapter as _;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use rstest::rstest;
use std::collections::BTreeSet;

const CHAT_BODY: &str = r#"{"messages":[{"role":"user","content":"hi"}]}"#;

fn prepare_chat(slug: &str, selected: &Deployment, body: &str) -> PreparedChat {
    let request = serde_json::from_str(body).unwrap();
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: selected.model.clone(),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Compatible::from_slug(slug)
        .unwrap()
        .prepare(
            &operation,
            selected,
            &CatalogCapabilities {
                chat_models: BTreeSet::new(),
                text_models: BTreeSet::new(),
            },
        )
        .unwrap();
    let PreparedRequest::Compatible(binding) = prepared else {
        panic!("compatible request")
    };
    let (PreparedRequest::Chat(chat) | PreparedRequest::Stream(chat)) = *binding.inner else {
        panic!("chat request")
    };
    *chat
}

#[rstest]
#[case::deepinfra_buffered("deepinfra", "https://deepinfra.test/v1", false)]
#[case::deepinfra_streamed("deepinfra", "https://deepinfra.test/v1", true)]
#[case::featherless_ai("featherless_ai", "https://featherless.test/v1", false)]
#[case::text_completion_inception("text-completion-inception", "https://inception.test/v1", false)]
#[case::publicai("publicai", "https://publicai.test/v1", false)]
fn sdk_hosts_accept_json(#[case] slug: &str, #[case] base: &str, #[case] streamed: bool) {
    let params = format!(r#"{{"model":"gpt-4o","api_base":"{base}","api_key":"fixture-key"}}"#);
    let selected = deployment("", &[], &params);
    let body = format!(r#"{{"messages":[{{"role":"user","content":"hi"}}],"stream":{streamed}}}"#);
    let prepared = prepare_chat(slug, &selected, &body);
    assert_eq!(
        prepared.http.headers.get("accept").unwrap(),
        "application/json"
    );
}

#[test]
fn base_handler_hosts_send_no_accept() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://mock.test/v1","api_key":"fixture-key"}"#,
    );
    let deepseek = prepare_chat("deepseek", &selected, CHAT_BODY);
    assert!(deepseek.http.headers.get("accept").is_none());
    let cometapi = prepare_chat("cometapi", &selected, CHAT_BODY);
    assert!(cometapi.http.headers.get("accept").is_none());
    let heroku = prepare_chat("heroku", &selected, CHAT_BODY);
    assert!(heroku.http.headers.get("accept").is_none());
    let compactifai = prepare_chat("compactifai", &selected, CHAT_BODY);
    assert!(compactifai.http.headers.get("accept").is_none());
    let datarobot = prepare_chat("datarobot", &selected, CHAT_BODY);
    assert!(datarobot.http.headers.get("accept").is_none());
    let gradient_ai = prepare_chat("gradient_ai", &selected, CHAT_BODY);
    assert!(gradient_ai.http.headers.get("accept").is_none());
}

#[test]
fn experimental_handler_sends_no_accept() {
    let selected = deployment(
        "",
        &[("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER", "true")],
        r#"{"model":"gpt-4o","api_base":"https://deepinfra.test/v1","api_key":"fixture-key"}"#,
    );
    let prepared = prepare_chat("deepinfra", &selected, CHAT_BODY);
    assert!(prepared.http.headers.get("accept").is_none());
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert_eq!(body.get("stream"), Some(&Json::Bool(false)));
}

#[test]
fn sdk_host_body_writes_only_a_requested_stream() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://deepinfra.test/v1","api_key":"fixture-key"}"#,
    );
    let buffered = prepare_chat("deepinfra", &selected, CHAT_BODY);
    let buffered_body: Object = serde_json::from_slice(&buffered.http.body).unwrap();
    assert!(!buffered_body.contains_key("stream"));
    let streamed = prepare_chat(
        "deepinfra",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    let streamed_body: Object = serde_json::from_slice(&streamed.http.body).unwrap();
    assert_eq!(streamed_body.get("stream"), Some(&Json::Bool(true)));
}

#[test]
fn text_completion_inception_writes_a_buffered_stream_flag() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://inception.test/v1","api_key":"fixture-key"}"#,
    );
    let prepared = prepare_chat("text-completion-inception", &selected, CHAT_BODY);
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert_eq!(body.get("stream"), Some(&Json::Bool(false)));
}

#[test]
fn text_completion_inception_ignores_the_experimental_flag() {
    let selected = deployment(
        "",
        &[("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER", "true")],
        r#"{"model":"gpt-4o","api_base":"https://inception.test/v1","api_key":"fixture-key"}"#,
    );
    let prepared = prepare_chat("text-completion-inception", &selected, CHAT_BODY);
    assert_eq!(
        prepared.http.headers.get("accept").unwrap(),
        "application/json"
    );
}

#[test]
fn a_caller_accept_wins() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://deepinfra.test/v1","api_key":"fixture-key"}"#,
    );
    let body =
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"Accept":"text/plain"}}"#;
    let deepinfra = prepare_chat("deepinfra", &selected, body);
    assert_eq!(deepinfra.http.headers.get("accept").unwrap(), "text/plain");
    assert_eq!(
        deepinfra.http.headers.get_all("accept").iter().count(),
        1_usize
    );
    let featherless = prepare_chat("featherless_ai", &selected, body);
    assert_eq!(
        featherless.http.headers.get("accept").unwrap(),
        "text/plain"
    );
    assert_eq!(
        featherless.http.headers.get_all("accept").iter().count(),
        1_usize
    );
}
