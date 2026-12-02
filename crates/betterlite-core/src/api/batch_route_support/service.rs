use betterlite_config::sections::batch_route_support::Settings;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;

use crate::api::executed_batch_input::provider::{FilesApiProbe, executed_provider_for};
use crate::api::executed_batch_input::row::batch_error;
use crate::api::executed_batch_runner::UPLOAD_GUIDANCE;
use crate::api::executed_batch_runner::ports::RunnerClock;

use super::error::BatchRouteSupportError;
use super::fallback::check_openai_fallback_unservable;
use super::input::{
    BatchRouteSupportInput, CreateProviderBatchCall, FallbackCall, StoredBatchCall,
};
use super::lookup::{ManagedFileStorageLookup, resolve_managed_input_file_storage_url};
use super::provider::{ProviderBatchCreate, create_provider_batch_for_managed_file};
use super::result::{BatchRouteSupportResult, ResolvedInputFileStorageUrl};
use super::runner::{DATABASE_REQUIRED_MESSAGE, batch_from_database};
use super::tags::{litellm_metadata_of, request_tags};

// The dependencies one batch-route call reads besides its input record
pub struct BatchRouteSupport<'deps, Provider> {
    pub settings: &'deps Settings,
    pub provider: &'deps Provider,
    pub files: Option<&'deps dyn ManagedFileStorageLookup>,
    pub probe: &'deps dyn FilesApiProbe,
    pub resolution: &'deps ResolutionContext<'deps>,
    pub clock: &'deps dyn RunnerClock,
}

impl<Provider> BatchRouteSupport<'_, Provider>
where
    Provider: ProviderBatchCreate,
{
    pub async fn run(
        &self,
        input: &BatchRouteSupportInput,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        match input {
            BatchRouteSupportInput::RequestTags { data } => {
                Ok(BatchRouteSupportResult::RequestTags {
                    tags: request_tags(data)?,
                })
            }
            BatchRouteSupportInput::LitellmMetadataOf { data } => {
                let mut updated = data.clone();
                litellm_metadata_of(&mut updated)?;
                Ok(BatchRouteSupportResult::LitellmMetadataOf { data: updated })
            }
            BatchRouteSupportInput::ExecutedBatchRunner => Err(BatchRouteSupportError::Proxy(
                Box::new(batch_error(400, DATABASE_REQUIRED_MESSAGE)),
            )),
            BatchRouteSupportInput::BatchFromDatabase { call } => self.database_result(call),
            BatchRouteSupportInput::InputFileMustBeManaged { model, credentials } => {
                self.managed_file_result(model, credentials).await
            }
            BatchRouteSupportInput::OpenaiFallback { call } => self.fallback_result(call),
            BatchRouteSupportInput::ResolveInputFileStorageUrl { input_file_id } => {
                self.storage_url_result(input_file_id).await
            }
            BatchRouteSupportInput::CreateProviderBatch { call } => self.create_result(call).await,
        }
    }

    fn database_result(
        &self,
        call: &StoredBatchCall,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        let answer = batch_from_database(call, self.clock.utc_now())?;
        Ok(BatchRouteSupportResult::BatchFromDatabase(answer))
    }

    async fn managed_file_result(
        &self,
        model: &str,
        credentials: &JsonObject,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        if executed_provider_for(credentials, self.probe, self.resolution)
            .await
            .is_none()
        {
            return Ok(BatchRouteSupportResult::InputFileNeedNotBeManaged);
        }
        let message = format!(
            "Batches for {model} run inside LiteLLM, so the input file must be a LiteLLM managed file: {UPLOAD_GUIDANCE}"
        );
        Err(BatchRouteSupportError::Proxy(Box::new(batch_error(
            400, &message,
        ))))
    }

    fn fallback_result(
        &self,
        call: &FallbackCall,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        check_openai_fallback_unservable(
            call.requested_provider.as_deref(),
            call.api_key.as_ref(),
            self.settings,
            &call.not_found_message,
        )?;
        Ok(BatchRouteSupportResult::OpenaiFallback)
    }

    async fn storage_url_result(
        &self,
        input_file_id: &str,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        let (url, diagnostics) =
            resolve_managed_input_file_storage_url(self.files, input_file_id).await;
        Ok(BatchRouteSupportResult::ResolvedInputFileStorageUrl(
            ResolvedInputFileStorageUrl { url, diagnostics },
        ))
    }

    async fn create_result(
        &self,
        call: &CreateProviderBatchCall,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        let created =
            create_provider_batch_for_managed_file(self.provider, self.files, call).await?;
        Ok(BatchRouteSupportResult::CreatedProviderBatch(created))
    }
}
