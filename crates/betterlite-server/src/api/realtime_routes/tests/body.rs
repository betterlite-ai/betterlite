use axum::http::StatusCode;
use serde_json::json;

use super::support::{app, call, content_type, fake, read, services, small_body_services};
use super::{SDP, body_json, encoded};

#[tokio::test]
async fn webrtc_bounded_body() {
    let fake = fake();
    let application = app(&services(&fake));
    let token = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": 5000,
    }));

    let oversized = vec![b'x'; 16 * 1024 * 1024 + 1];
    let (status, headers, body) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            &oversized,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(content_type(&headers), "application/json");
    let error = body_json(&body);
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["param"], "body");
    assert_eq!(error["error"]["code"], "request_too_large");
    assert!(fake.events().is_empty());
    assert!(fake.exchanges().is_empty());
    assert!(fake.post_failures().is_empty());

    // The body is read before the token's expiry is checked, so the size answer wins.
    let expired = encoded(json!({
        "v": "realtime_v1",
        "ephemeral_key": "ep-test",
        "model_id": "allowed",
        "expires_at": 999,
    }));
    let small = app(&small_body_services(&fake));
    let (status, _, body) = read(
        call(
            &small,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {expired}")),
            None,
            &[b'x'; 9],
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body_json(&body)["error"]["code"], "request_too_large");

    // An ordinary body below the limit still reaches the provider.
    let (status, _, _) = read(
        call(
            &application,
            "/v1/realtime/calls",
            "",
            Some(&format!("Bearer {token}")),
            None,
            SDP,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(fake.exchanges().len(), 1);
}
