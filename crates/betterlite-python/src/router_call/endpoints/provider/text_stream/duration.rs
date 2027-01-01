use super::{Errors, GenericError};
use std::time::Instant;

pub(super) fn check(errors: &Errors, timer: Option<(Instant, f64)>) -> Result<(), GenericError> {
    if let Some((opened, limit)) = timer
        && opened.elapsed().as_secs_f64() > limit
    {
        let message = format!("Stream exceeded max streaming duration of {limit:?}s");
        return Err(GenericError::from(errors.classify(
            message,
            Some(408),
            None,
        )));
    }
    Ok(())
}
