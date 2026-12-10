use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::error_body::denial_response;

use crate::user_contracts::decode_user_info_query;
use crate::user_contracts::query::{MAX_ENCODED_USER_ID_LENGTH, MAX_USER_ID_LENGTH};
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V2, UserInfoError};

use super::support::injected_failure;

async fn error_body(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body reads");
    serde_json::from_slice(&bytes).expect("the error body is JSON")
}

async fn assert_denial(error: &UserInfoError, status: StatusCode, code: &str, message: &str) {
    let response = denial_response(&error.proxy_exception());
    assert_eq!(response.status(), status);
    let body = error_body(response).await;
    assert_eq!(body["error"]["message"].as_str(), Some(message));
    assert_eq!(
        body["error"]["type"].as_str(),
        Some("internal_server_error")
    );
    assert!(body["error"]["param"].is_null());
    assert_eq!(body["error"]["code"].as_str(), Some(code));
}

#[tokio::test]
async fn route_error_mapping() {
    assert_denial(
        &UserInfoError::Forbidden {
            user_id: String::from("u2"),
            caller: String::from("u1"),
        },
        StatusCode::FORBIDDEN,
        "403",
        "key not allowed to access this user's info. user_id=u2, key's user_id=u1",
    )
    .await;
    assert_denial(
        &UserInfoError::UserNotFound {
            user_id: String::from("u2"),
        },
        StatusCode::NOT_FOUND,
        "404",
        "User u2 not found",
    )
    .await;
    assert_denial(
        &UserInfoError::UserNotFoundV2 {
            user_id: String::from("u2"),
        },
        StatusCode::NOT_FOUND,
        "404",
        "User not found: u2",
    )
    .await;
    assert_denial(
        &UserInfoError::UserIdRequired,
        StatusCode::BAD_REQUEST,
        "400",
        "user_id is required. Either pass it as a query parameter or authenticate with a user-bound key.",
    )
    .await;
    assert_denial(
        &UserInfoError::DatabaseNotConnectedV2(DATABASE_NOT_CONNECTED_V2),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
        DATABASE_NOT_CONNECTED_V2,
    )
    .await;
    assert_denial(
        &UserInfoError::Store(injected_failure()),
        StatusCode::INTERNAL_SERVER_ERROR,
        "500",
        "a stored row cannot be decoded",
    )
    .await;
    assert_eq!(UserInfoError::Store(injected_failure()).http_status(), None);
}

#[test]
fn query_decoder_error() {
    assert_eq!(decode_user_info_query("", None), None);
    assert_eq!(
        decode_user_info_query("user_id=u+1", Some("u 1")),
        Some(String::from("u+1"))
    );
    assert_eq!(
        decode_user_info_query("", Some("u+1")),
        Some(String::from("u+1"))
    );
    assert_eq!(decode_user_info_query("other=1", Some("u 1")), None);
    assert_eq!(decode_user_info_query("user_id=%00", Some("u 1")), None);
    let oversized = "a".repeat(MAX_ENCODED_USER_ID_LENGTH + 1);
    assert_eq!(
        decode_user_info_query(&format!("user_id={oversized}"), Some("u 1")),
        None
    );
    let long_valid = "a".repeat(MAX_USER_ID_LENGTH);
    assert_eq!(
        decode_user_info_query(&format!("user_id={long_valid}"), Some("u 1")),
        Some(long_valid)
    );
}
