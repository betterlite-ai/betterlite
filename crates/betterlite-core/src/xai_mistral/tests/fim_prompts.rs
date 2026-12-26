#![cfg(test)]
use crate::api::resource_sdk_settings::live_chains::fixtures::environment_only;
use crate::dispatch::tests::support::deployment;
use crate::operation::text_completion::TextCompletionCallInput;
use crate::xai_mistral::fim as codestral_fim;
use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use std::time::Duration;

use super::{fim_prompts, fim_server, finish_server, proxied_client};

#[tokio::test]
async fn fim_renders_the_requested_custom_prompt_template() {
    let wire = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let (server, url) = fim_server("200 OK", &[("content-type", "application/json")], wire);
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = url;
    let input = CompletionRequest::parse(
        br#"{"model":"fim","prompt":"before","initial_prompt_value":"[INST] ","final_prompt_value":" [/INST]","roles":{"user":{"pre_message":"<user>","post_message":"</user>"}}}"#,
    )
    .unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    let answer = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    .unwrap()
    .buffered()
    .unwrap();
    assert_eq!(
        answer.response.choices.first().unwrap().text.as_deref(),
        Some("hi")
    );
    let sent = finish_server(server).await;
    let body: Object = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(
        body.get("prompt").unwrap().as_str().unwrap(),
        "[INST] <user>before</user> [/INST]"
    );
}

#[tokio::test]
async fn fim_refuses_an_incomplete_custom_prompt_template() {
    let input =
        CompletionRequest::parse(br#"{"prompt":"before","initial_prompt_value":"[INST] "}"#)
            .unwrap();
    let call = TextCompletionCallInput {
        deployment: deployment("id", Duration::from_secs(8)),
        request: &input,
        logging: None,
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    else {
        panic!("expected a rejection")
    };
    assert_eq!(error.status, 400);
    assert!(
        error.message.contains("final_prompt_value"),
        "{}",
        error.message
    );
}

#[rstest]
#[case::missing_initial(
    r#"{"prompt":"before","final_prompt_value":"","roles":{}}"#,
    "needs initial_prompt_value"
)]
#[case::missing_roles(
    r#"{"prompt":"before","initial_prompt_value":"","final_prompt_value":""}"#,
    "needs roles"
)]
#[case::initial_not_text(r#"{"prompt":"before","initial_prompt_value":7}"#, "not a string")]
#[case::final_not_text(
    r#"{"prompt":"before","initial_prompt_value":"","final_prompt_value":7}"#,
    "not a string"
)]
#[case::roles_not_a_map(
    r#"{"prompt":"before","initial_prompt_value":"","final_prompt_value":"","roles":7}"#,
    "not a role map"
)]
#[tokio::test]
async fn fim_refuses_a_malformed_custom_prompt_template(#[case] body: &str, #[case] message: &str) {
    let input = CompletionRequest::parse(body.as_bytes()).unwrap();
    let call = TextCompletionCallInput {
        deployment: deployment("id", Duration::from_secs(8)),
        request: &input,
        logging: None,
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    else {
        panic!("expected a rejection")
    };
    assert_eq!(error.status, 400);
    assert!(error.message.contains(message), "{}", error.message);
}
