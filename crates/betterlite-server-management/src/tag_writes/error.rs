#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub struct TagWriteError {
    // Every failure the three tag routes answer is an HTTPException detail string, rethrown as a 500.
    pub detail: String,
}
