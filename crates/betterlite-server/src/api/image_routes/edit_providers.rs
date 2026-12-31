use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use std::sync::{Mutex, PoisonError};
use tokio::sync::OnceCell;

use betterlite_config::sections::azure_url_policy::AzureCredentials;
use betterlite_config::types::ModelDeployment;
use betterlite_context::media_config_selection::image_edit::ImageEditConfigTag;
use betterlite_core::api::image_edit_call::call::{ImageEditCall, ImageInput};
use betterlite_core::api::image_edit_call::entry::ImageEditEntry;
use betterlite_core::api::image_edit_call::error::{ImageEditError, ImageEditException};
use betterlite_core::api::image_edit_call::logging::{ImageEditLogger, PreCallRecord};
use betterlite_core::api::image_edit_call::send::{
    CustomEditLookup, CustomEditProviders, ImageEditProvider, ImageEditProviderSource,
};
use betterlite_core::api::image_edit_call::service::ImageEdits;
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::ImageEditProviderConfig;
use betterlite_core::operation::image_edit::{ImageEditFiles, ImageEditResult};
use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{self, CallUpdate};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageFile, ImageParams, ImageResponse};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::image_edits::family::SUPPORTED_OPENAI_PARAMS;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::de::DeserializeOwned;

use self::edit_catalog::EditCatalog;
use self::recraft::RecraftEdits;
use self::stability::StabilityEdits;
use self::{azure::AzureEdits, bedrock::BedrockEdits, bfl::BflEdits};
use self::{fal::FalEdits, hosted_vllm::HostedVllmEdits, openai::OpenAiEdits};
use super::operations::answer::generated;
use super::operations::{count, text};
use super::{ImageCalls, error};

mod azure;
mod bedrock;
mod bfl;
mod edit_catalog;
mod fal;
mod handler;
mod hosted_vllm;
mod openai;
mod recraft;
mod stability;
mod tests;

// one provider per edit config the route has a send for; every other tag answers B999's missing-config error and sends nothing
struct RouteEditProviders<'call> {
    openai: OpenAiEdits<'call>,
    azure: AzureEdits<'call>,
    stability: StabilityEdits<'call>,
    bedrock: BedrockEdits<'call>,
    hosted_vllm: HostedVllmEdits<'call>,
    recraft: RecraftEdits<'call>,
    fal: FalEdits<'call>,
    bfl: BflEdits<'call>,
}

impl<'call> RouteEditProviders<'call> {
    const fn new(
        port: (&'call ImageCalls, &'call OnceCell<ResponseHeaders>),
        deployment: &'call ChatDeployment,
        azure: Option<&'call AzureCredentials>,
        catalog: EditCatalog<'call>,
        kept: &'call Mutex<Option<ImageEditResult>>,
    ) -> Self {
        let (calls, headers) = port;
        Self {
            openai: OpenAiEdits {
                headers,
                calls,
                deployment,
                kept,
            },
            azure: AzureEdits {
                calls,
                credentials: azure,
                kept,
            },
            stability: StabilityEdits { calls, catalog },
            bedrock: BedrockEdits { calls, catalog },
            hosted_vllm: HostedVllmEdits { calls, kept },
            recraft: RecraftEdits { calls },
            fal: FalEdits {
                calls,
                kept,
                catalog,
            },
            bfl: BflEdits { calls },
        }
    }
}

impl ImageEditProviderSource for RouteEditProviders<'_> {
    fn provider(&self, tag: &ImageEditConfigTag) -> Option<&dyn ImageEditProvider> {
        match tag {
            ImageEditConfigTag::OpenAi(_model) => Some(&self.openai),
            ImageEditConfigTag::Azure => Some(&self.azure),
            ImageEditConfigTag::Stability(_model) => Some(&self.stability),
            ImageEditConfigTag::Bedrock(_model) => Some(&self.bedrock),
            ImageEditConfigTag::HostedVllm(_model) => Some(&self.hosted_vllm),
            ImageEditConfigTag::Recraft => Some(&self.recraft),
            ImageEditConfigTag::FalAi(_model) => Some(&self.fal),
            ImageEditConfigTag::BlackForestLabs => Some(&self.bfl),
            // the studio and Vertex ports serve these edits
            ImageEditConfigTag::AzureAi(_)
            | ImageEditConfigTag::Gemini(_)
            | ImageEditConfigTag::LiteLlmProxy
            | ImageEditConfigTag::VertexAi(_)
            | ImageEditConfigTag::OpenRouter(_) => None,
        }
    }
}

// the proxy registers no custom image handler, so no provider name is in custom_provider_map
struct NoCustomEdits;

impl CustomEditProviders for NoCustomEdits {
    fn lookup(&self, _provider: &str) -> CustomEditLookup<'_> {
        CustomEditLookup::Missing
    }
}

// OpenAIImageEditConfig's names and map_openai_params, which hands the options back unchanged; Azure inherits both
struct OpenAiOptions;

impl ImageEditProviderConfig for OpenAiOptions {
    type Error = ImageEditError;
    type Mapped = ImageParams;

    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
    }

    fn map_openai_params(
        &self,
        options: &ImageEditOptionalRequestParams,
        _model: &str,
        _drop_params: bool,
    ) -> Result<ImageParams, ImageEditError> {
        Ok(serde_json::to_value(options).and_then(serde_json::from_value)?)
    }
}

// Logging.update_from_kwargs on the call's logging object, with the kwargs image_edit received
struct RouteEditLogger {
    state: LoggingState,
    kwargs: ImageParams,
}

impl ImageEditLogger for RouteEditLogger {
    fn update_from_kwargs(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        let update = CallUpdate {
            model: Some(record.model),
            user: record.user,
            optional_params: record.optional_params,
            additional_params: IndexMap::from([(
                String::from("custom_llm_provider"),
                Json::Text(record.custom_llm_provider),
            )]),
        };
        updates::update_from_kwargs(
            &mut self.state,
            &self.kwargs,
            Some(&record.litellm_params),
            update,
        )
        .map_err(|source| PrePostError::CallbackFailed {
            message: source.to_string(),
        })
    }
}

// litellm.aimage_edit for the picked deployment: its model, key, base and timeout, the form's uploads and its options
pub(super) async fn edit(
    port: (&ImageCalls, &OnceCell<ResponseHeaders>),
    deployment: &ChatDeployment,
    prompt: Option<&str>,
    files: ImageEditFiles<'_>,
    options: &ImageParams,
) -> Result<ImageEditResult, ImageRouteFailure> {
    let calls = port.0;
    let setup = &calls.generation;
    let (entry, azure) = setup.entry(&calls.executor.deployments, deployment).unzip();
    let call = edit_call(deployment, prompt, &files, options, entry)?;
    let snapshot = calls.executor.model_cost.load();
    let context = setup.context(&snapshot.catalog);
    let catalog = EditCatalog {
        snapshot: &snapshot,
        resolution: &context,
    };
    let kept = Mutex::new(None);
    let providers = RouteEditProviders::new(port, deployment, azure, catalog, &kept);
    let edits = ImageEdits {
        settings: &setup.edit_settings,
        resolution: &context,
        providers: &providers,
        custom: &NoCustomEdits,
        global_drop_params: setup.drop_params,
    };
    let redactor = &calls.executor.redactor;
    let model = &deployment.litellm_model;
    let state = logging_state(redactor, "aimage_edit", model, "", &call.kwargs)
        .map_err(|source| error::provider_failure(500, source.to_string()))?;
    let mut logger = RouteEditLogger {
        state,
        kwargs: call.kwargs.clone(),
    };
    let operation = ImageEditEntry {
        operation: &edits,
        logger: &mut logger,
        redactor,
    };
    let answer = operation.aimage_edit(&call).await;
    let sdk = kept.lock().unwrap_or_else(PoisonError::into_inner).take();
    finish(answer, sdk)
}

// the declared fields leave the kwargs, and the deployment's litellm_params join them as the router hands both to aimage_edit
fn edit_call(
    deployment: &ChatDeployment,
    prompt: Option<&str>,
    files: &ImageEditFiles<'_>,
    options: &ImageParams,
    entry: Option<&ModelDeployment>,
) -> Result<ImageEditCall, ImageRouteFailure> {
    let mut kwargs = options.clone();
    let image_count = count(kwargs.shift_remove("n"))?;
    let quality = chosen(&mut kwargs, "quality")?;
    let response_format = chosen(&mut kwargs, "response_format")?;
    let size = text(&mut kwargs, "size")?;
    let user = text(&mut kwargs, "user")?;
    if let Some(key) = &deployment.api_key {
        let secret = Json::Text(key.expose_secret().to_owned());
        kwargs.insert(String::from("api_key"), secret);
    }
    if !deployment.api_base.is_empty() {
        let base = Json::Text(deployment.api_base.clone());
        kwargs.insert(String::from("api_base"), base);
    }
    if let Some(version) = entry.and_then(|found| found.litellm_params.api_version.clone()) {
        kwargs.insert(String::from("api_version"), Json::Text(version));
    }
    let images = files.image.unwrap_or_default();
    Ok(ImageEditCall {
        image: ImageInput::Many(images.iter().map(uploaded).collect()),
        prompt: prompt.map(str::to_owned),
        model: Some(deployment.litellm_model.clone()),
        mask: files.mask.and_then(<[ImageEditFile]>::first).map(uploaded),
        count: image_count,
        quality,
        response_format,
        size,
        user,
        extra_headers: None,
        extra_query: None,
        extra_body: None,
        timeout: Some(deployment.timeout_seconds),
        custom_llm_provider: None,
        kwargs,
        client: None,
    })
}

// a declared option image_edit types as str: a known value takes its variant and any other text reaches the provider as given
fn chosen<Choice>(kwargs: &mut ImageParams, name: &str) -> Result<Option<Choice>, ImageRouteFailure>
where
    Choice: DeserializeOwned,
{
    let Some(value) = text(kwargs, name)? else {
        return Ok(None);
    };
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map(Some)
        .map_err(|source| error::provider_failure(400, format!("{name}: {source}")))
}

// a form upload as image_edit receives it: the bytes the route read, under the name the form gave
fn uploaded(file: &ImageEditFile) -> ImageFile {
    ImageFile {
        filename: file.name.clone(),
        content: file.content.clone(),
        content_type: None,
    }
}

// the route answers the SDK's own body when the OpenAI edit ran, and B999's response for every other provider
fn finish(
    answer: Result<ImageResponse, ImageEditException>,
    sdk: Option<ImageEditResult>,
) -> Result<ImageEditResult, ImageRouteFailure> {
    match (answer, sdk) {
        (Ok(_response), Some(result)) => Ok(result),
        (Ok(response), None) => {
            let ImageGenerationResult { reply, body } = generated(response)?;
            Ok(ImageEditResult { reply, body })
        }
        (Err(exception), _sdk) => Err(error::provider_failure(
            exception.class.metadata().status_code,
            exception.message,
        )),
    }
}
