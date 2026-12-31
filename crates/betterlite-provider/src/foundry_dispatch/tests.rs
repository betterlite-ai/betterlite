#![cfg(test)]

mod agent_cases;
mod cases;
mod chat_cases;
mod claude_cases;
mod embedding_cases;
mod http_cases;
mod invariants;
mod support;

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    use crate::provider::Provider;
    use betterlite_openai::openai_base_config::CatalogCapabilities;
    use betterlite_openai::text_completion_execution::http::headers::HeaderSecret;
    use secrecy::SecretString;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    let model = "mistral-large";
    let request = fixture::chat(model);
    let target = fixture::target(model);
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let provider = Provider::from_slug("azure_ai", &Arc::default()).unwrap();
    let mut headers = fixture::supplied(&request);
    headers.merged.insert(
        String::from("Content-Type"),
        HeaderSecret(SecretString::from("text/plain")),
    );
    let prepared = headers
        .scope(async { provider.prepare(&request, &target, &catalog).unwrap() })
        .await;
    let PreparedRequest::Chat(sent) = prepared else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
    assert_eq!(sent.http.headers["content-type"], "application/json");
}
