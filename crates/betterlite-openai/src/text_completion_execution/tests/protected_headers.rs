use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_context::non_default_params::Params;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::{Map, Value};

use super::super::http::headers::HeaderSecret;
use super::super::request::prepared::PreparedOptions;
use super::{completion, executor, unsupported};
use crate::text_completion_request::CompletionRequest;

#[tokio::test]
async fn prepared_options_are_final() {
    let request = completion(r#""hello""#);
    let options = PreparedOptions {
        params: Map::from_iter([("max_completion_tokens".to_owned(), Value::from(2_i64))]),
        headers: IndexMap::from([(
            "Authorization".to_owned(),
            HeaderSecret(SecretString::from("Bearer caller-credential")),
        )]),
    };
    let built = executor()
        .prepare_text(
            &unsupported("text-completion-openai/gpt-3.5-turbo-instruct"),
            &request,
            &Settings::default(),
            (true, Some(&options)),
        )
        .await
        .unwrap();
    assert_eq!(built.request.optional_params, options.params);
    assert_eq!(built.headers, options.headers);
    assert!(!format!("{:?}", built.headers).contains("caller-credential"));
}

#[test]
fn request_debug_redacts_headers() {
    let request = CompletionRequest::parse(
        br#"{"prompt":"cat","headers":{"Authorization":"Bearer private-marker"},"extra_headers":{"api-key":"extra-marker"}}"#,
    ).unwrap();
    let again = request.clone();
    assert_eq!(request, again);
    let prepared = request
        .scoped_headers
        .prepare(
            request.extra_headers.as_ref(),
            &Params::new(),
            "text-completion-openai",
        )
        .unwrap();
    let auth = prepared.get("Authorization").unwrap();
    let key = prepared.get("api-key").unwrap();
    assert_ne!(auth, key);
    assert!(!format!("{:?}", request.scoped_headers).contains("marker"));
    let debug = format!("{request:?}");
    assert!(debug.contains("CompletionRequest"));
    assert!(!debug.contains("marker"), "{debug}");
    let bridge = serde_json::to_value(request.extra_headers.as_ref().unwrap()).unwrap();
    assert_eq!(bridge["api-key"], "extra-marker");
    assert!(!format!("{:?}", request.extra_headers).contains("marker"));
    assert!(bridge.get("Authorization").is_none());
    let wire = serde_json::to_value(&request).unwrap();
    assert!(wire.get("headers").is_none());
    assert!(wire.get("extra_headers").is_none());
}

#[test]
fn scoped_order_respects_hook_edits() {
    let source = br#"{"provider_specific_header":{"custom_llm_provider":"together_ai","extra_headers":{"x-scope":"original"}}}"#;
    let mut request = CompletionRequest::parse(
        br#"{"prompt":"hello","provider_specific_header":{"custom_llm_provider":"together_ai","extra_headers":{"x-scope":"edited"}}}"#,
    ).unwrap();
    let edited = request.scoped_headers.clone();
    request.scoped_headers.reorder(Some(source));
    assert_eq!(request.scoped_headers, edited);
    request.scoped_headers.reorder(None);
    assert_eq!(request.scoped_headers, edited);
    request.scoped_headers.reorder(Some(b"invalid"));
    assert_eq!(request.scoped_headers, edited);
}

#[test]
fn scoped_order_recovers_caller_order() {
    let source = br#"{"provider_specific_header":{"custom_llm_provider":"together_ai","extra_headers":{"x-scope":"first","X-Scope":"second"}}}"#;
    let mut request = CompletionRequest::parse(
        br#"{"prompt":"hello","headers":{"x-added":"hook"},"provider_specific_header":{"custom_llm_provider":"together_ai","extra_headers":{"X-Scope":"second","x-scope":"first"}}}"#,
    ).unwrap();
    request.scoped_headers.reorder(Some(source));
    let headers = request
        .scoped_headers
        .prepare(None, &Params::new(), "together_ai")
        .unwrap();
    let names: Vec<_> = headers.keys().map(String::as_str).collect();
    assert_eq!(names, ["x-added", "x-scope", "X-Scope"]);
}
