#![cfg(test)]

use super::provider_request;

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
