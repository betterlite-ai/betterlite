use super::{FineTuningCreate, job_data};
use crate::api::fine_tuning_create::{
    CreateFineTuningJobCall, FineTuningCreateDispatch, FineTuningCreateError,
    FineTuningCreateTarget, OpenAiCreateCall,
};
use crate::api::resource_sdk_settings::ResourceSdkRequestOptions;
use crate::api::resource_sdk_settings::timeout::FineTuningTimeout;

impl<Dispatch: FineTuningCreateDispatch> FineTuningCreate<Dispatch> {
    pub(super) async fn target(
        &self,
        call: &CreateFineTuningJobCall,
        timeout: FineTuningTimeout,
    ) -> Result<FineTuningCreateTarget, FineTuningCreateError<Dispatch::Error>> {
        let options = ResourceSdkRequestOptions::from(&call.params);
        let settings = &self.settings;
        let target = match call.custom_llm_provider.as_str() {
            "openai" => FineTuningCreateTarget::OpenAi(OpenAiCreateCall {
                is_async: call.is_async,
                data: job_data(call, &call.hyperparameters, None)?,
                api_base: settings.openai_base(&options),
                api_key: settings.openai_api_key(&options).cloned(),
                api_version: settings.openai_api_version(&options).map(str::to_owned),
                organization: settings.openai_organization(&options).map(str::to_owned),
                timeout,
                max_retries: call.params.max_retries,
            }),
            "azure" => FineTuningCreateTarget::Azure(self.azure(call, timeout, &options).await?),
            "vertex_ai" => {
                FineTuningCreateTarget::Vertex(self.vertex(call, timeout, &options).await?)
            }
            provider => {
                return Err(FineTuningCreateError::Unsupported {
                    provider: provider.to_owned(),
                });
            }
        };
        Ok(target)
    }
}
