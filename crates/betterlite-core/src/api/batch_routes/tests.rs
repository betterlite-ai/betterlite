#![cfg(test)]

use super::{ProviderHints, cancel_input, fallback, model_data};
use crate::api::batch_provider_cancel::{BatchProviderCancelInput, CancelCall};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use secrecy::ExposeSecret as _;

#[rstest]
#[case::path(["openai","azure","azure","azure"],Some("openai"))]
#[case::body(["","openai","azure","azure"],Some("openai"))]
#[case::header(["","","openai","azure"],Some("openai"))]
#[case::query(["","","","xai"],Some("xai"))]
#[case::empty(["","","",""],None)]
fn cancellation_provider_precedence(#[case] values: [&str; 4], #[case] expected: Option<&str>) {
    let [path, body, header, query] = values;
    let hints = ProviderHints {
        path: Some(path.to_owned()),
        header: Some(header.to_owned()),
        query: Some(query.to_owned()),
    };
    let mut data = JsonObject::new();
    data.insert("batch_id".to_owned(), Json::Text("old".to_owned()));
    data.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(body.to_owned()),
    );
    let provider = fallback(
        &mut data,
        hints,
        |fields, name| {
            assert!(fields.is_empty());
            assert_eq!(name, expected.unwrap_or("openai"));
            fields.insert("api_key".to_owned(), Json::Text(String::from("team")));
            Ok(())
        },
        |fields, requested| {
            assert_eq!(requested, expected);
            assert!(fields.contains_key("api_key"));
            Ok::<(), ()>(())
        },
    )
    .unwrap();
    assert_eq!(provider, expected.unwrap_or("openai"));
}

#[test]
fn cancellation_effect_order() {
    let result = fallback(
        &mut JsonObject::new(),
        ProviderHints::default(),
        |_, _| Err("team"),
        |_, _| panic!("fallback ran after team failure"),
    );
    assert_eq!(result.unwrap_err(), "team");
    let refused = fallback(
        &mut JsonObject::new(),
        ProviderHints::default(),
        |_, _| Ok(()),
        |_, _| Err("no key"),
    );
    assert_eq!(refused.unwrap_err(), "no key");
}

#[test]
fn encoded_cancel_credentials() {
    let mut data = JsonObject::new();
    let fields = r#"{"api_base":"https://mock.test","api_key":"sk-model","custom_llm_provider":"openai","max_retries":0,"model":"m"}"#;
    let credentials: JsonObject = serde_json::from_str(fields).unwrap();
    model_data(&mut data, &credentials, "batch_a");
    assert!(!data.contains_key("file_id"));
    assert!(!data.contains_key("custom_llm_provider"));
    assert_eq!(
        data.get("batch_id"),
        Some(&Json::Text(String::from("batch_a")))
    );
    let BatchProviderCancelInput::Cancel(call) = cancel_input(&data, "openai", "batch_a").unwrap()
    else {
        panic!("expected cancellation")
    };
    assert_eq!(call.batch_id, "batch_a");
    assert_eq!(call.provider.0, "openai");
    assert_eq!(call.model.as_deref(), Some("m"));
    assert_eq!(call.params.api_base.as_deref(), Some("https://mock.test"));
    assert_eq!(call.params.api_key.unwrap().expose_secret(), "sk-model");
    assert_eq!(call.params.max_retries, Some(0));
    assert_eq!(
        call.call,
        CancelCall::Async {
            model_in_kwargs: None
        }
    );
}
