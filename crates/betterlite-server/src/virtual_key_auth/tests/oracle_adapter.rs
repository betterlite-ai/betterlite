use std::collections::BTreeMap;
use std::error::Error as _;

use crate::virtual_key_auth::oracle_support::database::DatabaseFixture;
use crate::virtual_key_auth::oracle_support::error::OracleError;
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
        method: "POST".to_owned(),
        path: "/v1/chat/completions".to_owned(),
        headers: BTreeMap::new(),
        body: r#"{"model":"gpt-test"}"#.to_owned(),
        allow_user_auth: false,
        metrics_required: false,
        database: DatabaseFixture { enabled: false },
        litellm_key_header_name: None,
        model: None,
    })
    .await
    .unwrap();
    assert_eq!(denied.outcome, "denied");
    assert_eq!(denied.status, Some(401));

    let allowed = observe(ObserveInput {
        mode: "websocket".to_owned(),
        master_key: Some("sk-master".to_owned()),
        path: "/v1/realtime".to_owned(),
        model: Some("gpt-test".to_owned()),
        headers: BTreeMap::from([("authorization".to_owned(), "Bearer sk-master".to_owned())]),
        allow_user_auth: false,
        metrics_required: false,
        database: DatabaseFixture { enabled: false },
        litellm_key_header_name: None,
        method: String::new(),
        body: String::new(),
    })
    .await
    .unwrap();
    assert_eq!(allowed.outcome, "allowed");
    assert_eq!(allowed.close, None);
}

#[tokio::test]
async fn oracle_database_lookup_rejects_unknown_key() {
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
    assert!(matches!(&error, OracleError::HeaderName(_)));
    assert!(error.source().is_some());

    let value_error = header_map(&[("x-test", "invalid\nvalue")]).unwrap_err();
    assert!(matches!(&value_error, OracleError::HeaderValue(_)));
    assert!(value_error.source().is_some());

    let request_error = request("invalid method", "/", &[], "").unwrap_err();
    assert!(matches!(&request_error, OracleError::Request(_)));
    assert!(request_error.source().is_some());

    let Err(config_error) = config("general_settings: [") else {
        panic!("malformed configuration must fail");
    };
    assert!(matches!(&config_error, OracleError::Config(_)));
    assert!(config_error.source().is_some());
}

#[rstest::rstest]
#[case::absent(r#"{"mode":"http"}"#, false)]
#[case::disabled(
    r#"{"mode":"http","allow_user_auth":false,"metrics_required":false,"has_database":false}"#,
    false
)]
#[case::enabled(
    r#"{"mode":"http","allow_user_auth":true,"metrics_required":true,"has_database":true}"#,
    true
)]
fn oracle_boolean_fields_use_wire_defaults(#[case] source: &str, #[case] expected: bool) {
    let input = serde_json::from_str::<ObserveInput>(source).unwrap();
    assert_eq!(input.allow_user_auth, expected);
    assert_eq!(input.metrics_required, expected);
    assert_eq!(input.database.enabled, expected);
    assert_eq!(
        serde_json::to_string(&input.database).unwrap(),
        expected.to_string()
    );
}

#[tokio::test]
async fn oracle_http_keeps_first_casefolded_header() {
    let input = serde_json::from_str::<ObserveInput>(
        r#"{"mode":"http","master_key":"sk-master","path":"/v1/models",
        "headers":{"Authorization":"Bearer sk-master","authorization":"Bearer sk-wrong"}}"#,
    )
    .unwrap();
    let answer = observe(input).await.unwrap();
    assert_eq!(answer.outcome, "allowed");
    assert_eq!(answer.status, None);
}

#[tokio::test]
async fn oracle_websocket_denial_records_close_code() {
    let input = serde_json::from_str::<ObserveInput>(
        r#"{"mode":"websocket","master_key":"sk-master","path":"/v1/realtime"}"#,
    )
    .unwrap();
    let answer = observe(input).await.unwrap();
    assert_eq!(answer.outcome, "denied");
    assert_eq!(answer.status, Some(403));
    assert_eq!(answer.close, Some(1008));
}

#[rstest::rstest]
#[case::metrics(
    r#"{"mode":"http","master_key":"sk-master","metrics_required":false,"path":"/metrics"}"#
)]
#[case::no_master_admin(
    r#"{"mode":"http","path":"/global/spend/reset","headers":{"authorization":"Bearer sk-user"}}"#
)]
#[case::no_master_user_auth(
    r#"{"mode":"http","path":"/user/auth","headers":{"authorization":"Bearer sk-master"}}"#
)]
#[case::public_health(r#"{"mode":"http","master_key":"sk-master","path":"/health/liveliness"}"#)]
#[tokio::test]
async fn exempt_requests_pass_full_pipeline(#[case] source: &str) {
    let input = serde_json::from_str::<ObserveInput>(source).unwrap();
    let answer = observe(input).await.unwrap();
    assert_eq!(answer.outcome, "allowed");
    assert_eq!(answer.status, None);
}
