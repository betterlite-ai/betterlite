use super::super::model::Banner;
use super::support::{Fake, app, send};
use axum::{body::Body, http::Request};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use rstest::rstest;
use std::sync::Arc;
use tower::ServiceExt as _;

#[rstest]
#[case::anonymous_get(None, None, 401)]
#[case::user_get(None, Some("internal_user"), 200)]
#[case::viewer_get(None, Some("platform_viewer"), 200)]
#[case::admin_get(None, Some("platform_admin"), 200)]
#[case::anonymous_patch(Some("{}"), None, 401)]
#[case::user_patch(Some("{}"), Some("internal_user"), 403)]
#[case::viewer_patch(Some("{}"), Some("platform_viewer"), 403)]
#[case::org_patch(Some("{}"), Some("org_admin"), 403)]
#[case::admin_patch(Some("{}"), Some("platform_admin"), 500)]
#[tokio::test]
async fn auth_and_no_database(
    #[case] body: Option<&str>,
    #[case] role: Option<&str>,
    #[case] expected: u16,
) {
    let fake = Arc::new(Fake::default());
    let path = if body.is_some() {
        "/update/user_banner"
    } else {
        "/get/user_banner"
    };
    let (status, result) = send(app(&fake, false), path, body, role).await;
    assert_eq!(status.as_u16(), expected);
    if expected == 200 {
        assert_eq!(
            serde_json::from_str::<Banner>(&result.to_string()).unwrap(),
            Banner::default()
        );
    }
    assert!(fake.records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn republishes_and_replaces_all_fields() {
    let fake = Arc::new(Fake::default());
    let first = send(
        app(&fake, true),
        "/update/user_banner",
        Some(r#"{"enabled":true,"message":"hello","severity":"error"}"#),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(first.0.as_u16(), 200);
    assert_eq!(first.1["message"], "User banner updated successfully");
    let second = send(
        app(&fake, true),
        "/update/user_banner",
        Some(r#"{"enabled":true,"message":"hello","severity":"error"}"#),
        Some("platform_admin"),
    )
    .await;
    assert_ne!(
        first.1["banner"]["revision"],
        second.1["banner"]["revision"]
    );
    let revision = second.1["banner"]["revision"].as_str().unwrap();
    assert_eq!(revision.len(), 32);
    assert!(
        revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let third = send(
        app(&fake, true),
        "/update/user_banner",
        Some(r#"{"message":"replacement","revision":123}"#),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(third.0.as_u16(), 200);
    assert_eq!(third.1["banner"]["enabled"], false);
    assert_eq!(third.1["banner"]["severity"], "info");
    assert_eq!(third.1["banner"]["message"], "replacement");
    let read = send(
        app(&fake, true),
        "/get/user_banner",
        None,
        Some("internal_user"),
    )
    .await;
    assert_eq!(read.1, third.1["banner"]);
    let records = fake.records.lock().unwrap();
    assert_eq!(records.len(), 3);
    let record = records.last().unwrap();
    assert_eq!(record.object_id, "user_banner");
    assert_eq!(record.action, AuditAction::Updated);
    assert_eq!(record.table_name, AuditTable::UiSettings);
    let before: Banner = serde_json::from_str(
        records
            .first()
            .unwrap()
            .before_value
            .as_ref()
            .unwrap()
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(before, Banner::default());
    let after: Banner =
        serde_json::from_str(record.updated_values.as_ref().unwrap().as_str().unwrap()).unwrap();
    assert_eq!(after.message, "replacement");
}

#[rstest]
#[case::broken("garbage")]
#[case::null("null")]
#[case::invalid(r#"{"enabled":true}"#)]
#[tokio::test]
async fn corruption_reads_disabled(#[case] raw: &str) {
    let fake = Arc::new(Fake::default());
    *fake.raw.lock().unwrap() = Some(raw.to_owned());
    let (status, body) = send(
        app(&fake, true),
        "/get/user_banner",
        None,
        Some("internal_user"),
    )
    .await;
    assert_eq!(status.as_u16(), 200);
    assert_eq!(
        serde_json::from_str::<Banner>(&body.to_string()).unwrap(),
        Banner::default()
    );
}

#[tokio::test]
async fn invalid_update_has_no_effects() {
    let fake = Arc::new(Fake::default());
    let (status, body) = send(
        app(&fake, true),
        "/update/user_banner",
        Some(r#"{"enabled":true,"message":" "}"#),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(status.as_u16(), 422);
    assert_eq!(body["detail"][0]["loc"].as_array().unwrap().len(), 1);
    assert_eq!(body["detail"][0]["type"], "value_error");
    assert!(fake.raw.lock().unwrap().is_none());
    assert!(fake.records.lock().unwrap().is_empty());
}

#[rstest]
#[case::enabled(r#"{"enabled":"yes"}"#, "enabled", "bool_type")]
#[case::message(r#"{"message":3}"#, "message", "string_type")]
#[case::severity(r#"{"severity":"other"}"#, "severity", "literal_error")]
#[tokio::test]
async fn field_errors_are_structured(#[case] input: &str, #[case] field: &str, #[case] kind: &str) {
    let fake = Arc::new(Fake::default());
    let (status, body) = send(
        app(&fake, true),
        "/update/user_banner",
        Some(input),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(status.as_u16(), 422);
    assert_eq!(body["detail"][0]["loc"][0], "body");
    assert_eq!(body["detail"][0]["loc"][1], field);
    assert_eq!(body["detail"][0]["type"], kind);
}

#[rstest]
#[case::array("[]", "model_attributes_type")]
#[case::syntax("{", "json_invalid")]
#[case::field_syntax(r#"{"enabled":"#, "json_invalid")]
#[case::trailing("{} {}", "json_invalid")]
#[tokio::test]
async fn document_errors_are_structured(#[case] input: &str, #[case] kind: &str) {
    let fake = Arc::new(Fake::default());
    let (status, body) = send(
        app(&fake, true),
        "/update/user_banner",
        Some(input),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(status.as_u16(), 422);
    assert_eq!(body["detail"][0]["loc"].as_array().unwrap().len(), 1);
    assert_eq!(body["detail"][0]["loc"][0], "body");
    assert_eq!(body["detail"][0]["type"], kind);
}

#[tokio::test]
async fn long_message_names_the_limit() {
    let fake = Arc::new(Fake::default());
    let payload = format!(r#"{{"message":"{}"}}"#, "x".repeat(4001));
    let (status, body) = send(
        app(&fake, true),
        "/update/user_banner",
        Some(&payload),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(status.as_u16(), 422);
    assert_eq!(body["detail"][0]["type"], "string_too_long");
    assert_eq!(body["detail"][0]["loc"][1], "message");
}

#[tokio::test]
async fn route_limits_request_bytes() {
    let fake = Arc::new(Fake::default());
    let response = app(&fake, true)
        .oneshot(
            Request::patch("/update/user_banner")
                .body(Body::from(" ".repeat(0x0010_0001)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
    assert!(fake.raw.lock().unwrap().is_none());
}
