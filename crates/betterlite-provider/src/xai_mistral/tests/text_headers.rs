#![cfg(test)]

use super::listed;
use crate::prepared::PreparedRequest;
use crate::prepared::tests::text_headers as fixture;
use crate::xai_mistral::XaiMistralPrepared;
use rstest::rstest;

#[rstest]
#[case::mistral("mistral")]
#[case::xai("xai")]
#[tokio::test]
async fn text_headers(#[case] slug: &str) {
    let target = listed(&format!("{slug}/org/model"));
    let request = fixture::chat(&target.model);
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(sent)) =
        fixture::prepare(slug, target, &request).await
    else {
        panic!("expected xAI/Mistral")
    };
    fixture::wire(&sent.chat.http.headers, &sent.chat.http.body);
    assert_eq!(sent.chat.http.headers["authorization"], "Bearer secret");
}
