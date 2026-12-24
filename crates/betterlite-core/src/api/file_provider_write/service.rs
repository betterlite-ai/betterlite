use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::{DateTime, FixedOffset};
use uuid::Uuid;

use crate::api::resource_sdk_settings::ResourceSdkRequestOptions;
use crate::api::resource_sdk_settings::ResourceSdkSettings;
use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::client_kind::ClientKind;

use super::arguments::{
    create_request, delete_params, passthrough_guard, provider_id, upload_provider, write_timeout,
};
use super::{
    ConfigDelete, ConfigUpload, DeleteInput, DeleteLogger, DeleteTarget, FileWriteError,
    FileWriteProviders, LoggerSeed, ProviderCall, SuppliedClient, UploadInput, UploadTarget,
    WriteParams,
};

type Written<Value, Providers> =
    Result<Value, FileWriteError<<Providers as FileWriteProviders>::Error>>;
// OPENAI_COMPATIBLE_BATCH_AND_FILES_PROVIDERS, the names the OpenAI files client serves
const OPENAI_COMPATIBLE: [&str; 3] = ["openai", "hosted_vllm", "litellm_proxy"];
// get_openai_credentials or get_azure_credentials, whichever chain a dispatch branch takes
#[derive(Debug, Clone, Copy)]
enum CredentialSource {
    OpenAi,
    Azure,
}
pub struct FileWrite<'deps, Providers> {
    pub providers: Providers,
    pub settings: ResourceSdkSettings,
    pub resolution: &'deps ResolutionContext<'deps>,
    pub clock: fn() -> DateTime<FixedOffset>,
    pub call_ids: fn() -> Uuid,
    pub secrets: LiveSecrets,
}
// the two values every provider branch receives beside its credentials
#[derive(Debug, Clone, Copy)]
struct Invocation {
    mode: ClientKind,
    timeout: FineTuningTimeout,
}
impl<Providers: FileWriteProviders> FileWrite<'_, Providers> {
    // create_file, with acreate_file as its asynchronous mode: the guard, the deadline, then config-first dispatch
    pub async fn create_file(
        &self,
        mode: ClientKind,
        input: &UploadInput<Providers::Logger, Providers::Client>,
    ) -> Written<FileObject, Providers> {
        let params = &input.params;
        let Some(logger) = params.logger.as_ref() else {
            return Err(FileWriteError::LoggingObjectRequired);
        };
        let provider = upload_provider(mode, input);
        let named = provider.as_deref();
        passthrough_guard::<Providers::Error>(params.passthrough, named, input.purpose)?;
        let timeout = write_timeout::<_, _, Providers::Error>(params, named.unwrap_or("None"))?;
        let invocation = Invocation { mode, timeout };
        let data = create_request(input);
        let id = provider_id::<Providers::Error>(named)?;
        let configured = self.providers.files_config(id);
        let target = match configured {
            Some(config) => UploadTarget::Config(ConfigUpload {
                config,
                mode,
                headers: data.extra_headers.clone(),
                data,
                api_base: params.api_base.as_deref(),
                api_key: params.api_key.as_ref(),
                params,
                logger,
                client: params.client.as_ref().and_then(SuppliedClient::as_handler),
                timeout,
            }),
            None => {
                self.sdk_upload(invocation, named.unwrap_or("None"), params, data)
                    .await?
            }
        };
        self.providers
            .upload(target)
            .await
            .map_err(FileWriteError::Provider)
    }

    async fn sdk_upload<'call>(
        &self,
        invocation: Invocation,
        provider: &str,
        params: &'call WriteParams<Providers::Logger, Providers::Client>,
        data: FileCreate,
    ) -> Written<UploadTarget<'call, Providers>, Providers> {
        if OPENAI_COMPATIBLE.contains(&provider) {
            return Ok(UploadTarget::OpenAi {
                call: self
                    .provider_call(CredentialSource::OpenAi, invocation, params)
                    .await?,
                data,
            });
        }
        if provider == "azure" {
            return Ok(UploadTarget::Azure {
                call: self
                    .provider_call(CredentialSource::Azure, invocation, params)
                    .await?,
                data,
                params,
            });
        }
        Err(FileWriteError::UnsupportedUpload {
            provider: provider.to_owned(),
        })
    }

    // file_delete, with afile_delete as its asynchronous mode: the model hint, then compatible-first dispatch
    pub async fn delete_file(
        &self,
        mode: ClientKind,
        input: &DeleteInput<Providers::Logger, Providers::Client>,
    ) -> Written<FileDeleted, Providers> {
        let params = &input.params;
        let provider = self.hinted_provider(input);
        let timeout = write_timeout::<_, _, Providers::Error>(params, &provider)?;
        let invocation = Invocation { mode, timeout };
        let file_id = input.file_id.as_str();
        let target = if OPENAI_COMPATIBLE.contains(&provider.as_str()) {
            DeleteTarget::OpenAi {
                call: self
                    .provider_call(CredentialSource::OpenAi, invocation, params)
                    .await?,
                file_id,
            }
        } else if provider == "azure" {
            DeleteTarget::Azure {
                call: self
                    .provider_call(CredentialSource::Azure, invocation, params)
                    .await?,
                file_id,
                client: params.client.as_ref(),
                params: delete_params(params),
            }
        } else {
            self.config_delete(invocation, provider, input)?
        };
        self.providers
            .delete(target)
            .await
            .map_err(FileWriteError::Provider)
    }

    fn config_delete<'call>(
        &self,
        invocation: Invocation,
        provider: String,
        input: &'call DeleteInput<Providers::Logger, Providers::Client>,
    ) -> Written<DeleteTarget<'call, Providers>, Providers> {
        let id = provider_id::<Providers::Error>(Some(provider.as_str()))?;
        let Some(config) = self.providers.files_config(id) else {
            return Err(FileWriteError::UnsupportedDelete { provider });
        };
        let params = &input.params;
        Ok(DeleteTarget::Config(ConfigDelete {
            config,
            mode: invocation.mode,
            file_id: &input.file_id,
            params: delete_params(params),
            headers: input.extra_headers.clone().unwrap_or_default(),
            logger: self.delete_logger(invocation.mode, params),
            client: params.client.as_ref().and_then(SuppliedClient::as_handler),
            timeout: invocation.timeout,
        }))
    }

    // get_llm_provider(model, custom_llm_provider) may rename the provider; LiteLLM swallows its failure
    fn hinted_provider(&self, input: &DeleteInput<Providers::Logger, Providers::Client>) -> String {
        let declared = input
            .custom_llm_provider
            .clone()
            .unwrap_or_else(|| "openai".to_owned());
        let Some(model) = input.model.as_deref() else {
            return declared;
        };
        let request = ResolutionRequest {
            model,
            custom_llm_provider: Some(declared.as_str()),
            api_base: None,
            api_key: None,
        };
        let resolved = resolve(&request, self.resolution);
        resolved.map_or_else(|_error| declared, |found| found.provider.slug().to_owned())
    }

    fn delete_logger<'call>(
        &self,
        mode: ClientKind,
        params: &'call WriteParams<Providers::Logger, Providers::Client>,
    ) -> DeleteLogger<'call, Providers::Logger> {
        if let Some(existing) = params.logger.as_ref() {
            return DeleteLogger::Existing(existing);
        }
        DeleteLogger::Created(LoggerSeed {
            call_type: match mode {
                ClientKind::Sync => "file_delete",
                ClientKind::Asynchronous => "afile_delete",
            },
            start_time: (self.clock)(),
            litellm_call_id: params
                .litellm_call_id
                .clone()
                .unwrap_or_else(|| Some((self.call_ids)().to_string())),
            function_id: params.id.clone().unwrap_or_default(),
        })
    }

    // get_openai_credentials and get_azure_credentials: the call's value, then the litellm settings, then the environment
    async fn provider_call(
        &self,
        source: CredentialSource,
        invocation: Invocation,
        params: &WriteParams<Providers::Logger, Providers::Client>,
    ) -> Result<ProviderCall, LiveChainError> {
        let options = ResourceSdkRequestOptions::from(params);
        let mut call = ProviderCall {
            mode: invocation.mode,
            api_base: None,
            api_key: None,
            api_version: None,
            organization: None,
            timeout: invocation.timeout,
            max_retries: params.max_retries,
        };
        match source {
            CredentialSource::OpenAi => {
                call.api_base = Some(self.settings.openai_base(&options));
                call.api_key = self.settings.openai_api_key(&options).cloned();
                call.organization = self
                    .settings
                    .openai_organization(&options)
                    .map(str::to_owned);
            }
            CredentialSource::Azure => {
                let azure = self
                    .settings
                    .azure_credentials(&options, &self.secrets)
                    .await?;
                call.api_base = azure.api_base;
                call.api_key = azure.api_key;
                call.api_version = azure.api_version;
            }
        }
        Ok(call)
    }
}
