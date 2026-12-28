#![cfg(test)]

use super::{FilesError, SessionError, StatusError, StudioFileError};

#[test]
fn studio_preserves_provider_status() {
    let failure = StatusError::from_response(429, br#"{"error":{"message":"slow down"}}"#);
    let error = StudioFileError::from(FilesError::Status(Box::new(failure)));
    assert_eq!(error.status(), 429);
    assert_eq!(StudioFileError::List.status(), 400);
    assert_eq!(
        StudioFileError::Session(SessionError::Missing).status(),
        500
    );
}
