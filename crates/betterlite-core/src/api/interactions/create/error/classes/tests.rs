#![cfg(test)]

use super::body_timed_out;
use std::io::{Error as IoError, ErrorKind};

#[derive(Debug, thiserror::Error)]
#[error("operation timed out")]
struct TimedOutMarker;

#[derive(Debug, thiserror::Error)]
#[error("connection reset")]
struct ResetMarker;

#[test]
fn timed_out_io_kind_is_a_body_timeout() {
    assert!(body_timed_out(&IoError::from(ErrorKind::TimedOut)));
}

#[test]
fn wrapped_timeout_marker_is_a_body_timeout() {
    assert!(body_timed_out(&IoError::other(TimedOutMarker)));
}

#[test]
fn other_body_read_failures_are_not_a_body_timeout() {
    assert!(!body_timed_out(&IoError::from(ErrorKind::UnexpectedEof)));
    assert!(!body_timed_out(&IoError::other(ResetMarker)));
}
