use betterlite_models::model_registration::JsonObject;

use crate::api::batch_cost_finalize::BatchCostFinalizeInput;
use crate::api::batch_cost_finalize::access::{
    FileContentCall, ManagedFileContent, file_access_credentials, provider_output_file_id,
};
use crate::api::batch_cost_finalize::error::BatchCostFinalizeError;

// bytes.strip() trims these six ASCII bytes; Rust's trim_ascii leaves vertical tab in, so the six stay written out
const PYTHON_STRIP_BYTES: [u8; 6] = [b' ', b'\t', b'\n', b'\r', 0x0b, 0x0c];

// _fetch_batch_managed_file_content: afile_content reads the provider id with the router's file credentials and returns the raw bytes
pub(super) async fn fetch_managed_file_content<Files>(
    files: &Files,
    file_id: &str,
    custom_llm_provider: &str,
    litellm_params: &JsonObject,
) -> Result<Vec<u8>, BatchCostFinalizeError<Files::Error>>
where
    Files: ManagedFileContent,
{
    let resolved = provider_output_file_id(file_id);
    let call = FileContentCall {
        file_id: resolved.clone(),
        custom_llm_provider: custom_llm_provider.to_owned(),
        credentials: file_access_credentials(litellm_params),
    };
    files
        .content(&call)
        .await
        .map_err(|source| BatchCostFinalizeError::File {
            file_id: resolved,
            source,
        })
}

// _fetch_batch_output_file_content: a batch with no output file has no content to read
pub(super) async fn fetch_output_file_content<Files>(
    files: &Files,
    input: &BatchCostFinalizeInput,
) -> Result<Vec<u8>, BatchCostFinalizeError<Files::Error>>
where
    Files: ManagedFileContent,
{
    let file_id = input
        .batch
        .output_file_id
        .as_deref()
        .ok_or(BatchCostFinalizeError::MissingOutputFile)?;
    fetch_managed_file_content(files, file_id, input.provider.slug(), &input.litellm_params).await
}

// count_error_file_failed_requests: a failed or missing error file must not abort cost tracking, it reports no failures instead
pub(super) async fn count_error_file_failures<Files>(
    files: &Files,
    input: &BatchCostFinalizeInput,
) -> usize
where
    Files: ManagedFileContent,
{
    let Some(error_file_id) = input.batch.error_file_id.as_deref() else {
        return 0;
    };
    let fetched = fetch_managed_file_content(
        files,
        error_file_id,
        input.provider.slug(),
        &input.litellm_params,
    )
    .await;
    match fetched {
        Ok(content) => count_lines(&content),
        Err(error) => {
            tracing::debug!(
                file_id = error_file_id,
                %error,
                "Failed to fetch batch error file"
            );
            0
        }
    }
}

// _iter_batch_input_lines: a line that is only whitespace is not a request
fn count_lines(content: &[u8]) -> usize {
    content
        .split(|byte| *byte == b'\n')
        .filter(|line| line.iter().any(|byte| !PYTHON_STRIP_BYTES.contains(byte)))
        .count()
}
