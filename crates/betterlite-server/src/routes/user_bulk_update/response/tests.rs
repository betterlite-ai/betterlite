#![cfg(test)]

use axum::body::to_bytes;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::user_bulk_update::error::BulkError;

use super::error;

#[tokio::test]
async fn route_http_detail_envelope() {
    let response = error(&BulkError::HttpError {
        status: 500,
        message: String::from("Database not connected"),
    });
    assert_eq!(response.status(), 500);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonData>(&bytes).unwrap(),
        serde_json::from_str::<JsonData>(r#"{"detail":{"error":"Database not connected"}}"#)
            .unwrap()
    );
    let denied = error(&BulkError::Forbidden(
        "Only proxy admins can update all users at once.",
    ));
    assert_eq!(denied.status(), 403);
    let denied_body = to_bytes(denied.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonData>(&denied_body).unwrap(),
        serde_json::from_str::<JsonData>(
            r#"{"detail":"Only proxy admins can update all users at once."}"#
        )
        .unwrap()
    );
}

#[tokio::test]
async fn preflight_unexpected_500() {
    let response = error(&BulkError::ResponseShape);
    assert_eq!(response.status(), 500);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonData>(&bytes).unwrap(),
        serde_json::from_str::<JsonData>(
            r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
        )
        .unwrap()
    );
}
