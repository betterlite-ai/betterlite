use betterlite_db::budget_permission_rows::JsonData;

use crate::key_create::error::KeyCreateError;
use betterlite_server_management::key_access::error::{DetailShape, KeyAccessError};

#[test]
fn response_keeps_the_status_and_shape() {
    assert_eq!(
        KeyCreateError::text(400, "boom".to_owned()).response(),
        (Some(400_u16), Some(DetailShape::Text))
    );
    assert_eq!(
        KeyCreateError::http(401, "boom".to_owned()).response(),
        (Some(401_u16), Some(DetailShape::Error))
    );
}

#[test]
fn access_failure_keeps_its_status_and_detail() {
    let error = KeyCreateError::Access(KeyAccessError::CustomKeyDisabled);
    match error.failure() {
        Some((403, JsonData::Object(fields))) => assert!(fields.contains_key("error")),
        other => panic!("expected the shaped access failure, got {other:?}"),
    }
}
