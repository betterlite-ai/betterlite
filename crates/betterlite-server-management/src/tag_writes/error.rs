// Every failure the three tag routes answer is an HTTPException detail string, rethrown as a 500.
#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
pub struct TagWriteError {
    pub detail: String,
}
