use crate::user_contracts::decode_user_info_query;
use crate::user_contracts::query::{MAX_ENCODED_USER_ID_LENGTH, MAX_USER_ID_LENGTH};
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V2, UserInfoError};

use super::support::injected_failure;

// The route's B2400 conversion reads these two; the oracle's route-error-mapping case checks its body.
fn assert_denial(error: &UserInfoError, status: Option<u16>, message: &str) {
    assert_eq!(error.http_status(), status);
    assert_eq!(error.to_string(), message);
}

#[test]
fn route_error_mapping() {
    assert_denial(
        &UserInfoError::Forbidden {
            user_id: String::from("u2"),
            caller: String::from("u1"),
        },
        Some(403),
        "key not allowed to access this user's info. user_id=u2, key's user_id=u1",
    );
    assert_denial(
        &UserInfoError::UserNotFound {
            user_id: String::from("u2"),
        },
        Some(404),
        "User u2 not found",
    );
    assert_denial(
        &UserInfoError::UserNotFoundV2 {
            user_id: String::from("u2"),
        },
        Some(404),
        "User not found: u2",
    );
    assert_denial(
        &UserInfoError::UserIdRequired,
        Some(400),
        "user_id is required. Either pass it as a query parameter or authenticate with a user-bound key.",
    );
    assert_denial(
        &UserInfoError::DatabaseNotConnectedV2(DATABASE_NOT_CONNECTED_V2),
        Some(500),
        DATABASE_NOT_CONNECTED_V2,
    );
    assert_denial(
        &UserInfoError::Store(injected_failure()),
        None,
        "a stored row cannot be decoded",
    );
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
