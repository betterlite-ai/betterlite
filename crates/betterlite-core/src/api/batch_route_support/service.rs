use std::io;
use std::time::Duration;

use betterlite_config::sections::batch_route_support::Settings;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::ResolutionContext;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};
use crate::api::executed_batch_input::provider::{FilesApiProbe, executed_provider_for};
use crate::api::executed_batch_input::row::batch_error;
use crate::api::executed_batch_runner::UPLOAD_GUIDANCE;
use crate::api::executed_batch_runner::ports::RunnerClock;

use super::error::BatchRouteSupportError;
use super::fallback::check_fallback_unservable;
use super::input::{BatchCredentials, BatchRouteSupportInput, FallbackCall};
use super::lookup::{ManagedFileStorageLookup, resolve_managed_storage_url};
use super::provider::{ProviderBatchCreate, create_provider_batch};
use super::result::{BatchRouteSupportResult, ResolvedInputFileStorageUrl};
use super::runner::{DATABASE_REQUIRED_MESSAGE, batch_from_database};
use super::tags::{litellm_metadata_of, request_tags};

// how long a managed-file lookup or provider create may take before the route stops waiting
pub const PORT_DEADLINE: Duration = Duration::from_secs(30);

// counts a JSON body without keeping it, so a body over the byte limit is refused before it is allocated
struct CountingWriter {
    limit: usize,
    written: usize,
    over: bool,
}

impl io::Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(bytes.len());
        if self.written > self.limit {
            self.over = true;
            return Err(io::Error::other("the request body is over its byte limit"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// The dependencies one batch-route call reads besides its input record
pub struct BatchRouteSupport<'deps, Provider> {
    pub settings: &'deps Settings,
    pub provider: &'deps Provider,
    pub files: Option<&'deps dyn ManagedFileStorageLookup>,
    pub probe: &'deps dyn FilesApiProbe,
    pub resolution: &'deps ResolutionContext<'deps>,
    pub clock: &'deps dyn RunnerClock,
    pub limits: ApiLimits,
    pub deadline: Duration,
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
                self.check_request_bytes(data)?;
                Ok(BatchRouteSupportResult::RequestTags {
                    tags: request_tags(data, &self.limits)?,
                })
            }
            BatchRouteSupportInput::LitellmMetadataOf { data } => {
                self.check_request_bytes(data)?;
                let mut updated = data.clone();
                litellm_metadata_of(&mut updated)?;
                Ok(BatchRouteSupportResult::LitellmMetadataOf { data: updated })
            }
            BatchRouteSupportInput::ExecutedBatchRunner => Err(BatchRouteSupportError::Proxy(
                Box::new(batch_error(400, DATABASE_REQUIRED_MESSAGE)),
            )),
            BatchRouteSupportInput::BatchFromDatabase { call } => {
                let answer = batch_from_database(call, self.clock.utc_now())?;
                Ok(BatchRouteSupportResult::BatchFromDatabase(answer))
            }
            BatchRouteSupportInput::InputFileMustBeManaged { model, credentials } => {
                self.managed_file_result(model, credentials).await
            }
            BatchRouteSupportInput::OpenaiFallback { call } => self.fallback_result(call),
            BatchRouteSupportInput::ResolveInputFileStorageUrl { input_file_id } => {
                let (url, diagnostics) =
                    resolve_managed_storage_url(self.files, input_file_id, self.deadline).await;
                Ok(BatchRouteSupportResult::ResolvedInputFileStorageUrl(
                    ResolvedInputFileStorageUrl { url, diagnostics },
                ))
            }
            BatchRouteSupportInput::CreateProviderBatch { call } => {
                let created =
                    create_provider_batch(self.provider, self.files, call, self.deadline).await?;
                Ok(BatchRouteSupportResult::CreatedProviderBatch(created))
            }
        }
    }

    fn check_request_bytes(
        &self,
        data: &JsonObject,
    ) -> Result<(), BatchRouteSupportError<Provider::Error>> {
        let mut writer = CountingWriter {
            limit: self.limits.max_json_bytes,
            written: 0,
            over: false,
        };
        match serde_json::to_writer(&mut writer, data) {
            Ok(()) => Ok(()),
            Err(source) => {
                if writer.over {
                    return Err(BatchRouteSupportError::Limits(
                        ApiLimitError::JsonTooLarge {
                            observed: writer.written,
                            limit: self.limits.max_json_bytes,
                        },
                    ));
                }
                Err(BatchRouteSupportError::Encode { source })
            }
        }
    }

    async fn managed_file_result(
        &self,
        model: &str,
        credentials: &BatchCredentials,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        let values = credentials.to_values();
        if executed_provider_for(&values, self.probe, self.resolution)
            .await
            .is_none()
        {
            return Ok(BatchRouteSupportResult::InputFileNeedNotBeManaged);
        }
        let message = format!(
            "Batches for {model} run inside betterlite, so the input file must be a betterlite managed file: {UPLOAD_GUIDANCE}"
        );
        Err(BatchRouteSupportError::Proxy(Box::new(batch_error(
            400, &message,
        ))))
    }

    fn fallback_result(
        &self,
        call: &FallbackCall,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<Provider::Error>> {
        check_fallback_unservable(
            call.requested_provider.as_deref(),
            call.api_key.as_ref(),
            self.settings,
            &call.not_found_message,
        )?;
        Ok(BatchRouteSupportResult::OpenaiFallback)
    }
}
