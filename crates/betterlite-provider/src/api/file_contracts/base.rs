use async_trait::async_trait;

use super::config::CompleteUrlRequest;
use super::error::FileContractError;

#[async_trait]
pub trait BaseConfig: Send + Sync {
    async fn get_complete_url(
        &self,
        request: CompleteUrlRequest<'_>,
    ) -> Result<String, FileContractError> {
        request
            .api_base
            .map(str::to_owned)
            .ok_or(FileContractError::ApiBaseRequired)
    }
}
