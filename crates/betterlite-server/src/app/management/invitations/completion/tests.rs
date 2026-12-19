#![cfg(test)]

use std::collections::BTreeSet;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;

use super::{allow_catalog_user, provider_request};

#[test]
fn proxy_data_stays_out_of_the_provider_request() {
    let data = serde_json::from_str(
        r#"{
        "model":"test",
        "messages":[{"role":"user","content":"hi"}],
        "priority":0,
        "metadata":{"user_api_key":"secret"},
        "proxy_server_request":{"headers":{"authorization":"secret"}}
    }"#,
    )
    .unwrap();
    let (request, has_content) = provider_request(&data).unwrap();
    assert!(has_content);
    assert_eq!(request.model.as_deref(), Some("test"));
    assert_eq!(request.messages.len(), 1);
    assert!(request.passthrough.is_empty());
    assert!(data.contains_key("proxy_server_request"));
}

#[rstest]
#[case::extend(r#"["thinking"]"#, r#"["thinking","user"]"#)]
#[case::already_allowed(r#"["user"]"#, r#"["user"]"#)]
#[case::null("null", r#"["user"]"#)]
#[case::invalid(r#""invalid""#, r#""invalid""#)]
fn user_policy_preserves_caller_options(#[case] input: &str, #[case] expected: &str) {
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::from(["gpt-4o-mini".to_owned()]),
        text_models: BTreeSet::new(),
    };
    let mut request = ChatRequest::parse(br#"{"messages":[],"user":"caller"}"#).unwrap();
    let key = "allowed_openai_params";
    let original: JsonValue = serde_json::from_str(input).unwrap();
    request.passthrough.insert(key.to_owned(), original.clone());
    let other = Provider::Unsupported {
        model: "gpt-4o-mini".to_owned(),
    };
    allow_catalog_user(&mut request, &other, &catalog);
    assert_eq!(request.passthrough.get(key), Some(&original));
    let openai = Provider::OpenAi {
        model: "gpt-4o-mini".to_owned(),
    };
    allow_catalog_user(&mut request, &openai, &catalog);
    let wanted: JsonValue = serde_json::from_str(expected).unwrap();
    assert_eq!(request.passthrough.get(key), Some(&wanted));
}
