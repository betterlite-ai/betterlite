use crate::virtual_key_auth::oracle_support::{ObserveInput, observe, realtime_body};

#[tokio::test]
async fn oracle_adapter_preserves_http_and_websocket_answers() {
    assert_eq!(realtime_body(Some("gpt-test")), br#"{"model": "gpt-test"}"#);
    assert_eq!(realtime_body(None), br#"{"model": ""}"#);

    let denied = observe(ObserveInput {
        mode: "http".to_owned(),
        master_key: Some("sk-master".to_owned()),
        allow_user_auth: Some(false),
        metrics_required: Some(false),
        has_database: Some(false),
        litellm_key_header_name: None,
        method: "POST".to_owned(),
        path: "/v1/chat/completions".to_owned(),
        headers: std::collections::BTreeMap::new(),
        body: r#"{"model":"gpt-test"}"#.to_owned(),
        model: None,
    })
    .await
    .unwrap();
    assert_eq!(denied.outcome, "denied");
    assert_eq!(denied.status, Some(401));

    let allowed = observe(ObserveInput {
        mode: "websocket".to_owned(),
        master_key: Some("sk-master".to_owned()),
        allow_user_auth: Some(false),
        metrics_required: Some(false),
        has_database: Some(false),
        litellm_key_header_name: None,
        method: String::new(),
        path: "/v1/realtime".to_owned(),
        model: Some("gpt-test".to_owned()),
        headers: std::collections::BTreeMap::from([(
            "authorization".to_owned(),
            "Bearer sk-master".to_owned(),
        )]),
        body: String::new(),
    })
    .await
    .unwrap();
    assert_eq!(allowed.outcome, "allowed");
    assert_eq!(allowed.close, None);
}
