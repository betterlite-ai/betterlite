use std::error::Error as StdError;
use std::io::Error as IoError;

use axum::Error;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_body::RequestBodyError;

use crate::auth::body_buffering::BufferError;

use super::super::body::{BodyReadError, buffer_error};

#[test]
fn body_errors_a_body_over_the_limit_carries_both_numbers() {
    let error = buffer_error(BufferError::TooLarge { observed: 9 }, 4);
    assert!(matches!(
        error,
        BodyReadError::Json(RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
            observed: 9,
            limit: 4
        }))
    ));
}

#[test]
fn body_errors_an_unreadable_stream_keeps_its_source() {
    let source = Error::new(IoError::other("boom"));
    let error = buffer_error(BufferError::Unreadable(source), 4);
    let cause = StdError::source(&error).unwrap();
    assert_eq!(cause.to_string(), "boom");
    assert_eq!(error.comprehend_detail(), "boom");
}
