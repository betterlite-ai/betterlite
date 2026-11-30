use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::support::{
    self, BASE, KEY, REPLY, chat_http, field, first_content, loopback, proxied_client, serve_once,
};
use crate::azure_dispatch::call::{AdapterComposition, Composition};
use crate::foundry_dispatch::{AzureAi, AzureAiRequest};
use crate::operation::{ChatCompletion, ChatOperation, OperationRequest, OperationResult};
use crate::provider::Adapter as _;

const fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

// the optional parameters reach the body, and api_version becomes the URL query alone
fn chat_operation() -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("mistral-large"),
        request: support::request(
            r#"{"model":"mistral-large","messages":[{"role":"user","content":"hi"}],"max_tokens":7,"api_version":"2024-02-01"}"#,
        ),
        control: ControlOptions::default(),
    }))
}

// Runs prepare, execute and decode against a loopback server and returns the reply and the raw request
fn loopback_exchange() -> (OperationResult, String) {
    support::block_on(async {
        let (listener, api_base) = loopback().await;
        let deployment = support::deployment(&api_base, Some(KEY));
        let adapter = AzureAi::default();
        let prepared = adapter
            .prepare(&chat_operation(), &deployment, &catalog())
            .expect("the adapter prepares the chat call");
        let expected = chat_http(&prepared).body.clone();
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{REPLY}",
            REPLY.len()
        );
        let client = proxied_client();
        let (upstream, sent) = tokio::join!(
            adapter.execute(&client, &prepared, &deployment),
            serve_once(listener, &expected, &reply)
        );
        let decoded = adapter
            .decode(&prepared, upstream.expect("the loopback dispatch runs"))
            .expect("the adapter decodes the reply");
        (decoded, sent)
    })
}

fn assert_loopback_request(sent: &str) {
    assert!(sent.starts_with("POST /models/chat/completions?api-version=2024-02-01 HTTP/1.1"));
    let lower = sent.to_lowercase();
    assert!(lower.contains("authorization: bearer sk-foundry-fixture"));
    assert!(lower.contains("content-type: application/json"));
    let raw = sent.split("\r\n\r\n").nth(1).expect("the request body");
    let body: JsonValue = serde_json::from_str(raw).expect("the request body");
    assert_eq!(
        field(&body, "model"),
        &JsonValue::Text(String::from("mistral-large"))
    );
    assert_eq!(
        field(&body, "max_tokens"),
        &JsonValue::Number(Number::from(7_u8))
    );
    assert_eq!(first_content(&body), &JsonValue::Text(String::from("hi")));
}

pub(super) fn http_case() {
    let (decoded, sent) = loopback_exchange();
    let OperationResult::Chat(ChatCompletion::OpenAi(completion)) = decoded else {
        panic!("the loopback dispatch returns a chat reply");
    };
    assert_eq!(
        completion.choices[0].message.content.as_deref(),
        Some("hello")
    );
    assert_loopback_request(&sent);
    adapter_refuses_other_kinds();
}

// the adapter refuses the operation kinds it does not run
fn adapter_refuses_other_kinds() {
    let deployment = support::deployment(BASE, Some(KEY));
    let error = AzureAi::default()
        .prepare(
            &OperationRequest::AzureAi(AzureAiRequest),
            &deployment,
            &catalog(),
        )
        .expect_err("the other kind is refused");
    assert_eq!(
        error.to_string(),
        "betterlite does not run the provider operation through the azure_ai provider"
    );
}

const MODULE: (&str, &str) = ("https://module.example/models", "module-key");
const VARIABLES: &[(&str, &str)] = &[
    ("AZURE_AI_API_BASE", "https://variable.example/models"),
    ("AZURE_AI_API_KEY", "variable-key"),
];

// get_llm_provider fills AZURE_AI_API_BASE before litellm.api_base, and get_api_key reads litellm.api_key before AZURE_AI_API_KEY
#[rstest]
#[case::the_module_globals(Some(MODULE), &[], "module.example", "Bearer module-key")]
#[case::the_variables(None, VARIABLES, "variable.example", "Bearer variable-key")]
#[case::the_variable_base_and_the_module_key(
    Some(MODULE),
    VARIABLES,
    "variable.example",
    "Bearer module-key"
)]
fn a_deployment_without_its_own_values_falls_back_like_the_azure_ai_branch(
    #[case] module: Option<(&str, &str)>,
    #[case] variables: &[(&str, &str)],
    #[case] host: &str,
    #[case] authorization: &str,
) {
    let mut composition = Composition::default();
    if let Some((base, key)) = module {
        composition.globals.api_base = Some(base.to_owned());
        composition.globals.api_key = Some(SecretString::from(key));
    }
    composition.environment = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let mut deployment = support::deployment(BASE, None);
    deployment.api_base = String::new();
    let adapter = AzureAi {
        composition: AdapterComposition(Arc::new(composition)),
    };
    let prepared = adapter
        .prepare(&chat_operation(), &deployment, &catalog())
        .expect("the adapter prepares the chat call");
    let http = chat_http(&prepared);
    assert_eq!(http.url.host_str(), Some(host));
    assert_eq!(
        support::text_header(&http.headers, "authorization"),
        Some(authorization)
    );
}
