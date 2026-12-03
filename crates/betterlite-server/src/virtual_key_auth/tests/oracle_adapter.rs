use std::error::Error as _;

use crate::virtual_key_auth::oracle_support::error::Error;
use crate::virtual_key_auth::oracle_support::{ObserveInput, config, header_map, observe, request};

#[tokio::test]
async fn oracle_custom_header_is_deserialized_and_applied() {
    let input = serde_json::from_str::<ObserveInput>(
        r#"{"mode":"http","master_key":"sk-master","path":"/v1/models",
        "litellm_key_header_name":"x-custom-key","headers":{
        "authorization":"Bearer sk-wrong","x-custom-key":"Bearer sk-master"}}"#,
    )
    .unwrap();
    assert_eq!(
        input.litellm_key_header_name.as_deref(),
        Some("x-custom-key")
    );
    let answer = observe(input).await.unwrap();
    assert_eq!(answer.outcome, "allowed");
    assert_eq!(answer.status, None);
    let Err(error) = serde_json::from_str::<ObserveInput>(r#"{"mode":"http","unknown":true}"#)
    else {
        panic!("unknown fields must be rejected");
    };
    assert!(error.to_string().contains("unknown field"));
}

#[tokio::test]
async fn oracle_adapter_preserves_http_and_websocket_answers() {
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

    let unknown = observe(
        serde_json::from_str::<ObserveInput>(
            r#"{"mode":"http","master_key":"sk-master","has_database":true,
        "path":"/v1/models","headers":{"authorization":"Bearer sk-unknown"}}"#,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(unknown.outcome, "denied");
    assert_eq!(unknown.status, Some(401));
}

#[test]
fn oracle_errors_preserve_causes() {
    let error = header_map(&[("invalid header", "value")]).unwrap_err();
    assert!(matches!(&error, Error::HeaderName(_)));
    assert!(error.source().is_some());

    let error = header_map(&[("x-test", "invalid\nvalue")]).unwrap_err();
    assert!(matches!(&error, Error::HeaderValue(_)));
    assert!(error.source().is_some());

    let error = request("invalid method", "/", &[], "").unwrap_err();
    assert!(matches!(&error, Error::Request(_)));
    assert!(error.source().is_some());

    let Err(error) = config("general_settings: [") else {
        panic!("malformed configuration must fail");
    };
    assert!(matches!(&error, Error::Config(_)));
    assert!(error.source().is_some());
}
