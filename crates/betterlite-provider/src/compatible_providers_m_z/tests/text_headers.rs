#![cfg(test)]

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use super::deployment;
    use crate::prepared::PreparedRequest;
    let target = deployment(
        "",
        &[],
        r#"{"model":"glm-4","api_base":"https://zai.test/v1","api_key":"zai-key"}"#,
    );
    let request = fixture::chat("glm-4");
    let PreparedRequest::Chat(sent) = fixture::prepare("zai", target, &request).await else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
    let values: Vec<_> = sent
        .http
        .headers
        .get_all("x-scope")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, ["first", "second"]);
    assert_eq!(sent.http.headers.get_all("authorization").iter().count(), 1);
    assert!(sent.http.headers["authorization"].is_sensitive());
    assert_eq!(sent.http.headers["authorization"], "Bearer zai-key");
}
