#![cfg(test)]

use super::{PreviewError, convert, render};
use betterlite_models::prompt_contracts::{PromptParams, TestPromptRequest};
use rstest::rstest;

fn request(content: &str) -> TestPromptRequest {
    TestPromptRequest {
        dotprompt_content: format!("---\nmodel: demo\n{content}"),
        prompt_variables: None,
        conversation_history: None,
    }
}

fn expected(text: &str) -> PromptParams {
    serde_json::from_str(text).unwrap()
}

#[test]
fn renders_without_schema_checks() {
    let mut input = request(
        "input: {schema: {name: integer}}\noutput: {format: json}\nstream: false\nmax_tokens: 8\n---\nSystem: {{name}}\nUser: {{count + 1}}",
    );
    input.prompt_variables = Some(expected(r#"{"name":"<x>&","count":1}"#));
    assert_eq!(
        render(input).unwrap(),
        expected(
            r#"{"model":"demo","stream":true,"max_tokens":8,"messages":[{"role":"system","content":"&lt;x&gt;&amp;"},{"role":"user","content":"2"}]}"#
        )
    );
}

#[test]
fn keeps_system_before_history() {
    let mut input = request("---\nSystem: first\nUser: ignored\nAssistant: ignored\nSystem: last");
    input.conversation_history =
        Some(serde_json::from_str(r#"[{"role":"user","name":"me","content":"new"}]"#).unwrap());
    assert_eq!(
        render(input).unwrap(),
        expected(
            r#"{"model":"demo","stream":true,"messages":[{"role":"system","content":"first"},{"role":"system","content":"last"},{"role":"user","name":"me","content":"new"}]}"#
        )
    );
}

#[test]
fn metadata_messages_win() {
    let input = request("messages: [{role: user, content: replacement}]\n---\nUser: old");
    assert_eq!(
        render(input).unwrap(),
        expected(
            r#"{"model":"demo","stream":true,"messages":[{"role":"user","content":"replacement"}]}"#
        )
    );
}

#[test]
fn history_cannot_rescue_empty() {
    let mut input = request("---\n{{missing}}");
    input.conversation_history =
        Some(serde_json::from_str(r#"[{"role":"user","content":"new"}]"#).unwrap());
    assert!(matches!(render(input), Err(PreviewError::NoMessages)));
}

#[rstest]
#[case::absent("{{")]
#[case::empty("---\nmodel: ''\n---\n{{")]
#[case::null("---\nmodel: null\n---\n{{")]
fn model_checked_before_render(#[case] source: &str) {
    let mut input = request("");
    input.dotprompt_content = source.to_owned();
    assert!(matches!(render(input), Err(PreviewError::MissingModel)));
}

#[test]
fn conversion_keeps_raw_template() {
    let data = convert(b"---\r\nstream: false\r\n---\r\n {{broken\r\nnext  ").unwrap();
    assert_eq!(
        serde_json::to_string(&data).unwrap(),
        r#"{"content":"{{broken\nnext","metadata":{"stream":false}}"#
    );
    assert!(matches!(convert(&[0xff]), Err(PreviewError::Encoding(_))));
}

#[test]
fn errors_hide_template_text() {
    let error = render(request("---\n{{ private_body ")).unwrap_err();
    assert_eq!(format!("{error:?}"), "could not render the prompt");
    assert!(!error.to_string().contains("private_body"));
    assert!(matches!(error, PreviewError::Render(_)));
}

#[test]
fn output_limit_stops_writes() {
    let input = request(&format!(
        "---\n{{% for i in range(1024) %}}{}{{% endfor %}}!",
        "x".repeat(1024)
    ));
    assert!(matches!(render(input), Err(PreviewError::OutputSize(_))));
}

#[test]
fn sandbox_stops_excess_work() {
    let input = request(
        "---\n{% for i in range(1000) %}{% for j in range(1000) %}{{ i }}{% endfor %}{% endfor %}",
    );
    assert!(matches!(render(input), Err(PreviewError::Fuel(_))));
}

#[test]
fn empty_history_keeps_only_system() {
    let mut input = request("---\nSystem: rule\nUser: drop");
    input.conversation_history = Some(Vec::new());
    assert_eq!(
        render(input).unwrap(),
        expected(
            r#"{"model":"demo","stream":true,"messages":[{"role":"system","content":"rule"}]}"#
        )
    );
}
