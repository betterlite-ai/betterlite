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
    let model = "mistral-large";
    let request = fixture::chat(model);
    let target = fixture::target(model);
    let PreparedRequest::Chat(sent) = fixture::prepare("azure_ai", target, &request).await else {
        panic!("expected chat")
    };
    fixture::http(&sent.http);
}
