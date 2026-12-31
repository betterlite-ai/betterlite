#![cfg(test)]

mod agent_cases;
mod cases;
mod chat_cases;
mod claude_cases;
mod embedding_cases;
mod http_cases;
mod invariants;
mod support;

#[rstest::rstest]
#[case::azure_ai("https://model.services.ai.azure.com", "api-key", "provider-key")]
#[case::inference(
    "https://model.inference.ai.azure.com",
    "authorization",
    "Bearer provider-key"
)]
#[tokio::test]
async fn text_headers(#[case] base: &str, #[case] auth: &str, #[case] expected: &str) {
    use crate::prepared::tests::text_headers as fixture;

    use crate::operation::OperationRequest;
    use crate::prepared::PreparedRequest;
    use crate::provider::Provider;
    use betterlite_context::non_default_params::Params;
    use betterlite_openai::openai_base_config::CatalogCapabilities;
    use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
    use betterlite_openai::text_completion_request::CompletionRequest;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    let model = "mistral-large";
    let mut request = fixture::chat(model);
    let mut target = fixture::target(model);
    target.api_base = base.to_owned();
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let provider = Provider::from_slug("azure_ai", &Arc::default()).unwrap();
    let input = CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{"x-trace":"visible","x-scope":"first","X-Scope":"second","CoOkIe":"credential-sentinel","Content-Type":"text/plain"},"provider_specific_header":{"custom_llm_provider":"azure_ai","extra_headers":{"api-key":"caller-key","Authorization":"Bearer caller"}}}"#).unwrap();
    let headers = TextHeaders::prepare(&input, &Params::new(), "azure_ai", None).unwrap();
    fixture::attach(&mut request, headers);
    let OperationRequest::Chat(operation) = &request else {
        panic!("expected chat")
    };
    fixture::private(&operation.request);
    let prepared = provider.prepare(&request, &target, &catalog).unwrap();
    let PreparedRequest::Chat(sent) = prepared else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
    assert_eq!(sent.http.headers[auth], expected);
    assert_eq!(sent.http.headers.get_all(auth).iter().count(), 1);
    assert!(!format!("{sent:?}").contains("caller"));
    assert_eq!(sent.http.headers["content-type"], "application/json");
    let scopes: Vec<_> = sent.http.headers.get_all("x-scope").iter().collect();
    assert_eq!(scopes, ["first", "second"]);
}
