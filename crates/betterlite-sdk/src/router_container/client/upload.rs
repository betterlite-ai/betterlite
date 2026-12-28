use std::collections::BTreeMap;

use betterlite_core::api::container_file_endpoints::handler::ContainerConfigLookup as _;
use betterlite_core::api::container_file_upload::execution::{
    AsyncUploadExecutor, ContainerFileUploadCall,
};
use betterlite_core::containers::container_request_parameters::ContainerProviderConfig;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::container_contracts::config::BaseContainerConfig;
use betterlite_openai::api::container_contracts::error::BaseLlmException;
use betterlite_openai::api::container_contracts::records::ContainerFileObject;
use betterlite_openai::containers::container_file_http::request::ParamValue;
use betterlite_openai::containers::container_file_http::{
    ContainerFileHttpCall, ContainerFileHttpError, ContainerFileReply, GenericContainerHandler,
};
use betterlite_openai::openai_base_config::Object;

use super::super::keys::{CONTAINER_ID, CUSTOM_LLM_PROVIDER};
use super::super::stack::{Configs, NoPreCall};
use super::ContainerClient;

fn upload_config(
    configs: &Configs,
    kind: ContainerProviderConfig,
) -> Result<&dyn BaseContainerConfig, ContainerFileHttpError> {
    let provider = match kind {
        ContainerProviderConfig::OpenAi => ProviderId::Openai,
        ContainerProviderConfig::Azure => ProviderId::Azure,
    };
    configs.container_config(provider).ok_or_else(|| {
        ContainerFileHttpError::Provider(BaseLlmException {
            status_code: 400,
            message: format!("No container configuration for {CUSTOM_LLM_PROVIDER} '{provider}'"),
            headers: BTreeMap::new(),
        })
    })
}

impl AsyncUploadExecutor for ContainerClient {
    type Failure = ContainerFileHttpError;

    async fn aupload(
        &self,
        call: &ContainerFileUploadCall<'_>,
    ) -> Result<ContainerFileObject, Self::Failure> {
        let config = upload_config(&self.configs, call.provider_config)?;
        let params: Object = serde_json::to_value(call.litellm_params)
            .and_then(serde_json::from_value)
            .map_err(|source| ContainerFileHttpError::Json { source })?;
        let values = BTreeMap::from([(
            String::from(CONTAINER_ID),
            ParamValue::Text(call.container_id.to_owned()),
        )]);
        let handler = GenericContainerHandler {
            clients: self.transport.clone(),
            logging: NoPreCall,
        };
        let reply = handler
            .ahandle(&ContainerFileHttpCall {
                endpoint_name: call.endpoint_name,
                config,
                litellm_params: &params,
                logging: call.logging,
                extra_headers: call.extra_headers,
                extra_query: call.extra_query,
                timeout: None,
                values: &values,
                file: Some(call.file),
                blocking_client: None,
                async_client: None,
            })
            .await?;
        let ContainerFileReply::File(file) = reply else {
            return Err(ContainerFileHttpError::ParamType {
                field: "reply",
                expected: "a container file",
            });
        };
        Ok(file)
    }
}
