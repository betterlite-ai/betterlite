#![cfg(test)]

use super::{SessionError, StudioFileError};

#[test]
fn studio_preserves_provider_status() {
    let error = StudioFileError::Http {
        status: 429,
        message: "slow down".to_owned(),
    };
    assert_eq!(error.status(), 429);
    assert_eq!(StudioFileError::List.status(), 400);
    assert_eq!(
        StudioFileError::Session(SessionError::Missing).status(),
        500
    );
}
