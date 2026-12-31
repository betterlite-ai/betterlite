use std::mem;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_bedrock::canvas_edits::params::{
    SUPPORTED_OPENAI_PARAMS as CANVAS_PARAMS, map_openai_params as map_canvas_params,
};
use betterlite_bedrock::canvas_edits::selection::{ImageEditConfig, image_edit_config_for_model};
use betterlite_bedrock::canvas_edits::types::CanvasEditOptions;
use betterlite_bedrock::image_edits::error::ImageEditError as LeafError;
use betterlite_bedrock::image_edits::plan::{EditEnvironment, EditImage, EditPlan};
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::stability_edits::params::{
    SUPPORTED_OPENAI_PARAMS as STABILITY_PARAMS, map_openai_params as map_stability_params,
};
use betterlite_bedrock::stability_edits::types::{EditOptions, EditValue};
use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::ImageEditError;
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    ImageEditProviderConfig, OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::catalog::CatalogError;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_openai::api::image_contracts::records::{ImageParams, ImageResponse};
use betterlite_provider::bedrock_image_dispatch::call::{
    BedrockImageOperation, EditOperation, Transport,
};
use betterlite_provider::bedrock_image_dispatch::error::BedrockImageError;
use betterlite_provider::bedrock_image_dispatch::execute::dispatch;
use betterlite_provider::bedrock_image_dispatch::{BedrockImageRequest, BedrockImageResult};
use betterlite_provider::operation::{OperationRequest, OperationResult};

use super::super::ImageCalls;
use super::super::transport::RecordingClient;
use super::EditCatalog;
use super::handler::{OwnedEdit, duration};
use super::openai::upstream;
use crate::api::responses_read_routes::processor::ServerProcessor;

// bedrock_image_edit.image_edit: B634 and B638's Stability and Nova Canvas edits, signed with the process's AWS credential chain
pub(super) struct BedrockEdits<'call> {
    pub(super) calls: &'call ImageCalls,
    pub(super) client: &'call RecordingClient,
    pub(super) catalog: EditCatalog<'call>,
}

impl ImageEditProvider for BedrockEdits<'_> {
    // an unsupported model names nothing here, and map_edit_options raises its ValueError before any option is read
    fn supported_openai_params(&self, model: &str) -> Vec<String> {
        match self.config(model) {
            Ok(config) => BedrockOptions(config).supported_openai_params(model),
            Err(_unsupported) => Vec::new(),
        }
    }

    // both Bedrock edit configs send a JSON invoke body
    fn use_multipart_form_data(&self) -> bool {
        false
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        let config = self.config(model)?;
        optional_params_image_edit(&BedrockOptions(config), model, options, policy)
    }

    // B999 hands the mask beside the options, and both families take it among them as base64 text, as LiteLLM encodes the file
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let mut edit = OwnedEdit::new(&request, None);
        if let Some(mask) = request.mask {
            let encoded = Json::Text(STANDARD.encode(&mask.content));
            edit.optional_params.insert(String::from("mask"), encoded);
        }
        // the leaf reads the first image only, so that upload is the one the pending edit copies
        let images: Vec<EditImage> = request
            .images
            .first()
            .map(|image| EditImage::Bytes(image.content.clone()))
            .into_iter()
            .collect();
        let asynchronous = request.asynchronous;
        Ok(ImageEditStep::Pending(Box::pin(async move {
            self.sent(edit, &images, asynchronous).await
        })))
    }
}

impl BedrockEdits<'_> {
    // get_bedrock_image_edit_config_for_model: a Stability edit id, else the Nova Canvas flag on the model's catalog entry
    fn config(&self, model: &str) -> Result<ImageEditConfig, ImageEditError> {
        let costs = self.costs()?;
        let resolution = self.catalog.resolution;
        image_edit_config_for_model(model, &costs, resolution, &mut ModelCostKeys::default())
            .map_err(|unsupported| ImageEditError::Raised(unsupported.to_string()))
    }

    // litellm.model_cost as the selector reads it: the call's loaded map, parsed once per reload
    fn costs(&self) -> Result<Arc<ParamMap>, ImageEditError> {
        let derived = &self.calls.generation.bedrock_costs;
        let parsed = derived.get(self.catalog.snapshot, |loaded, _previous| {
            loaded
                .cost_map
                .entries
                .iter()
                .map(|(name, entry)| {
                    serde_json::from_str(entry.get()).map(|value| (name.clone(), value))
                })
                .collect::<Result<ParamMap, serde_json::Error>>()
                .map(Arc::new)
                .map_err(CatalogError::Json)
        });
        parsed
            .as_ref()
            .as_ref()
            .cloned()
            .map_err(|source| ImageEditError::Raised(source.to_string()))
    }

    // the edit arm's call: the bearer read, the region settings and the catalog B635's selector reads
    async fn sent(
        &self,
        mut edit: OwnedEdit,
        images: &[EditImage],
        asynchronous: bool,
    ) -> Result<ImageResponse, ImageEditError> {
        let setup = &self.calls.generation;
        let answer = setup.bedrock_bearer(edit.api_key.as_ref()).await;
        let bearer = answer.map_err(|source| ImageEditError::Raised(source.to_string()))?;
        let headers: Option<Vec<(String, String)>> = edit
            .extra_headers
            .take()
            .map(|found| found.into_iter().collect());
        let endpoints = &setup.bedrock_endpoints;
        let costs = self.costs()?;
        let operation = EditOperation {
            model: Some(&edit.model),
            prompt: edit.prompt.as_deref(),
            images,
            optional_params: mem::take(&mut edit.optional_params),
            extra_headers: headers.as_deref(),
            api_base: edit.api_base.as_deref(),
            api_key: edit.api_key.as_ref(),
            timeout: edit.timeout.map(duration).transpose()?,
            aimage_edit: asynchronous,
            environment: EditEnvironment {
                region_name: endpoints.aws_region_name.as_deref(),
                region: endpoints.aws_region.as_deref(),
                session_region: endpoints.session_region.as_deref(),
                runtime_endpoint: endpoints.aws_bedrock_runtime_endpoint.as_deref(),
                bearer_token: bearer.as_ref(),
            },
            now: SystemTime::now(),
            plan: EditPlan {
                model_cost: &costs,
                resolution: self.catalog.resolution,
            },
        };
        self.dispatched(operation, &edit).await
    }

    // B634's dispatch over the pooled client, logging on a state of the edit's own as the handler sends do
    async fn dispatched(
        &self,
        operation: EditOperation<'_, '_, '_>,
        edit: &OwnedEdit,
    ) -> Result<ImageResponse, ImageEditError> {
        let mut state = edit.logging(self.calls)?;
        let env = ServerProcessor::env(&self.calls.executor.redactor);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        // the leaf's future nests too deep for the route's own future to hold inline
        let result = Box::pin(dispatch(
            OperationRequest::BedrockImage(BedrockImageRequest),
            BedrockImageOperation::Edit(operation),
            &self.calls.generation.aws_credentials,
            Transport {
                factory: self.client,
                supplied: None,
            },
            &mut log,
        ))
        .await
        .map_err(|error| failed(&error))?;
        let OperationResult::BedrockImage(BedrockImageResult::Edit(reply)) = result else {
            let message = "the Bedrock image leaf answered another operation";
            return Err(ImageEditError::Raised(String::from(message)));
        };
        let mut recorded = self
            .client
            .record
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recorded.additional = reply.additional_headers;
        Ok(reply.response)
    }
}

// a Bedrock answer keeps its status and the BedrockError message; any other failure keeps the status its error carries
fn failed(error: &BedrockImageError) -> ImageEditError {
    if let BedrockImageError::Edit(LeafError::Provider {
        status,
        error: provider,
    }) = error
    {
        return upstream(*status, provider.error.message.clone());
    }
    error.status().map_or_else(
        || ImageEditError::Raised(error.to_string()),
        |status| upstream(status, error.to_string()),
    )
}

// the config the model picked, with that config's own supported names and map_openai_params
struct BedrockOptions(ImageEditConfig);

impl ImageEditProviderConfig for BedrockOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        let names: &[&str] = match self.0 {
            ImageEditConfig::Stability => &STABILITY_PARAMS,
            ImageEditConfig::NovaCanvas => &CANVAS_PARAMS,
        };
        names.iter().copied().map(str::to_owned).collect()
    }

    // the mask is still its name here; send puts the file's base64 in its place
    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        let params: ImageParams = serde_json::to_value(options).and_then(serde_json::from_value)?;
        match self.0 {
            ImageEditConfig::Stability => {
                let requested: EditOptions = params
                    .into_iter()
                    .map(|(name, value)| (name, EditValue::from(value)))
                    .collect();
                let mapped = map_stability_params(&requested, model, drop_params)
                    .map_err(|refused| ImageEditError::Raised(refused.to_string()))?;
                mapped
                    .into_iter()
                    .map(|(name, value)| match value.to_json() {
                        Some(json) => Ok((name, json)),
                        None => Err(ImageEditError::Raised(format!(
                            "the {name} option is a file"
                        ))),
                    })
                    .collect()
            }
            ImageEditConfig::NovaCanvas => {
                let requested = CanvasEditOptions::from_params(&params)
                    .map_err(|refused| ImageEditError::Raised(refused.to_string()))?;
                let mapped = map_canvas_params(&requested, drop_params);
                Ok(serde_json::to_value(&mapped.options).and_then(serde_json::from_value)?)
            }
        }
    }
}
