use std::collections::{BTreeMap, BTreeSet};

use betterlite_bedrock::invoke_primitives::url::InvokeEnvironment;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::openai_invoke::Surface;
use betterlite_bedrock::openai_invoke::auth::{HeaderInput, validate_environment};
use betterlite_bedrock::openai_invoke::body::{TransformMode, transform_request};
use betterlite_bedrock::openai_invoke::params::{
    Mapping, MappingError, map_params, supported_params, with_max_completion_tokens,
};
use betterlite_bedrock::openai_invoke::urls::{UrlRequest, complete_url};
use betterlite_bedrock::request_policy::{BedrockRequestPolicy, RequestValue};
use betterlite_config::sections::drop_params::Settings;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_prompts::arguments::json::Object;
use indexmap::{IndexMap, IndexSet};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Builder;

mod support;
mod tests;
use support::{Capabilities, Fetcher};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Url,
    Alias,
    Map,
    Headers,
    Body,
    Supported,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    action: Action,
    surface: Surface,
    model: String,
    catalog: BTreeSet<String>,
    base: Option<String>,
    options: ParamMap,
    requested: ParamMap,
    stream: bool,
    mode: TransformMode,
    messages: Vec<ChatMessage>,
    headers: IndexMap<String, String>,
    api_key: Option<SecretString>,
    bearer: Option<SecretString>,
    fields: Option<IndexSet<String>>,
    metadata: IndexMap<String, String>,
    #[serde(flatten)]
    drop: DropInput,
    #[serde(flatten)]
    mapping: MapInput,
    data_urls: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct DropInput {
    global_drop: bool,
    drop_params: bool,
}

#[derive(Deserialize)]
struct MapInput {
    replace_tokens: bool,
    supports_reasoning: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Output {
    Url(String),
    Params(ParamMap),
    Headers(IndexMap<String, String>),
    Body(Object),
    Supported(Vec<&'static str>),
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run(input))
    }
}

async fn run(input: &Input) -> HelperResult {
    let config = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let catalog = CatalogCapabilities {
        chat_models: input.catalog.clone(),
        text_models: BTreeSet::new(),
    };
    let mut capabilities = Capabilities(input.mapping.supports_reasoning);
    let output = match input.action {
        Action::Url => {
            let options = serde_json::from_slice(&serde_json::to_vec(&input.options)?)?;
            Output::Url(
                complete_url(&UrlRequest {
                    surface: input.surface,
                    model: &input.model,
                    api_base: input.base.as_deref(),
                    optional_params: &options,
                    stream: input.stream,
                    environment: InvokeEnvironment::default(),
                })
                .or_value_error()?,
            )
        }
        Action::Alias => Output::Params(with_max_completion_tokens(input.options.clone())),
        Action::Map => Output::Params(mapping(input, &config, &catalog, &mut capabilities).await?),
        Action::Supported => Output::Supported(
            supported_params(&config, &catalog, &input.model, &mut capabilities).await,
        ),
        Action::Headers => Output::Headers(headers(input)?),
        Action::Body => Output::Body(body(input).await?),
    };
    Ok(json!(output))
}

fn mapping_error(error: &MappingError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "UnsupportedParamsError".to_owned(),
        status: Some(MappingError::STATUS_CODE),
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: error.to_string(),
    })
}

fn headers(input: &Input) -> Result<IndexMap<String, String>, Box<HelperError>> {
    let policy = input.fields.as_ref().map(|fields| BedrockRequestPolicy {
        fields: fields.clone(),
    });
    let metadata = input
        .metadata
        .iter()
        .map(|(name, value)| (name.clone(), RequestValue::Text(value.clone())))
        .collect();
    let params = IndexMap::from([("metadata".to_owned(), RequestValue::Mapping(metadata))]);
    validate_environment(
        input.surface,
        &HeaderInput {
            headers: &input.headers,
            api_key: input.api_key.as_ref(),
            configured_bearer: input.bearer.as_ref(),
            policy: policy.as_ref(),
            litellm_params: &params,
        },
    )
    .or_value_error()
}

async fn body(input: &Input) -> Result<Object, Box<HelperError>> {
    let options = serde_json::from_slice(&serde_json::to_vec(&input.options)?)?;
    transform_request(
        input.surface,
        ChatContent {
            model: &input.model,
            messages: &input.messages,
            optional_params: &options,
            provider: Some("bedrock"),
            api_base: input.base.as_deref(),
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &BTreeMap::new(),
            downloads: &RefuseDownloads,
        },
        input.mode,
        &Fetcher(&input.data_urls),
    )
    .await
    .or_value_error()
}

async fn mapping(
    input: &Input,
    config: &OpenAiConfig,
    catalog: &CatalogCapabilities,
    capabilities: &mut Capabilities,
) -> Result<ParamMap, Box<HelperError>> {
    let mut settings = Settings::default();
    settings.policy.global_drop_params = input.drop.global_drop;
    map_params(
        Mapping {
            parent: ChatParams {
                config,
                catalog,
                replace_max_completion_tokens: input.mapping.replace_tokens,
            },
            model: &input.model,
            requested: &input.requested,
            existing: &input.options,
            settings: &settings,
            drop_params: input.drop.drop_params,
        },
        capabilities,
    )
    .await
    .map_err(|error| mapping_error(&error))
}
