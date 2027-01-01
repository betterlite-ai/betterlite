#![cfg(test)]

use super::{BTreeMap, FalAIError, OperationError, rejected};

#[test]
fn valid_error_headers_survive() {
    let error = FalAIError::Upstream {
        status: 429,
        message: "slow down".to_owned(),
        headers: BTreeMap::from([
            ("bad name".to_owned(), "invalid".to_owned()),
            ("x-bad-value".to_owned(), "one\ntwo".to_owned()),
            ("retry-after".to_owned(), "5".to_owned()),
        ]),
    };
    let OperationError::Provider { response } = rejected(&error) else {
        panic!("expected upstream error")
    };
    assert_eq!(response.status, 429);
    assert_eq!(response.headers.len(), 1);
    assert_eq!(response.headers.get("retry-after").unwrap(), "5");
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::operation::OperationRequest;
    use crate::prepared::PreparedRequest;
    use betterlite_openai::chat::ChatRequest;
    let mut operation = fixture::chat("up");
    let OperationRequest::Chat(chat) = &mut operation else {
        panic!("expected chat")
    };
    chat.request=ChatRequest::parse(br#"{"model":"vision","messages":[{"role":"user","content":[{"type":"text","text":"read"},{"type":"image_url","image_url":{"url":"https://test.example/file"}}]}]}"#).unwrap();
    let PreparedRequest::Fal(sent) =
        fixture::prepare("fal_ai", fixture::target("up"), &operation).await
    else {
        panic!("expected Fal")
    };
    fixture::wire(&sent.chat.http.headers, &sent.chat.http.body);
    assert_eq!(sent.chat.http.headers["authorization"], "Key provider-key");
}
