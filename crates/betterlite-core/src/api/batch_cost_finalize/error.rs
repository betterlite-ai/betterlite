use std::error::Error;

use thiserror::Error;

use crate::api::batch_output_usage::error::BatchOutputUsageError;

// The failures finalizing a batch's cost can raise; a provider file read's own error travels unchanged.
#[derive(Debug, Error)]
pub enum BatchCostFinalizeError<FileError>
where
    FileError: Error + 'static,
{
    #[error(transparent)]
    Usage(#[from] BatchOutputUsageError),
    #[error("Output file id is None cannot retrieve file content")]
    MissingOutputFile,
    #[error("reading the batch file `{file_id}` failed: {source}")]
    File {
        file_id: String,
        #[source]
        source: FileError,
    },
}
