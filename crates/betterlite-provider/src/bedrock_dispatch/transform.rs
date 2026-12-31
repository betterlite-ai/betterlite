use super::Completion;
use super::converse;
use super::converse::call_settings;
use super::gateway::{rejected, unavailable};
use super::mapping;
use super::platform::platform;
use super::runtime::BedrockRuntime;
use super::wire::Signed;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_bedrock::bedrock_model_capabilities::ModelInfoLookup;
use betterlite_bedrock::claude_invoke::request::{ClaudeInvokeRequest, TransformSources};
use betterlite_bedrock::claude_platform_inputs::body::PlatformWarning;
use betterlite_bedrock::converse_request::ConverseSettings;
use betterlite_bedrock::invoke_request::{
    Call,
    defaults::CohereDefaults,
    families::{Defaults, Families},
};
use betterlite_bedrock::mantle_chat::request;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::moonshot;
use betterlite_bedrock::openai_invoke::{
    Surface,
    body::{TransformMode, transform_request},
};
use betterlite_config::sections::claude_platform_inputs::PlatformEnvironment;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::error::ModelRecordError;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_prompts::anthropic::assembly::PromptDeps;
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::future::{Future, ready};

pub(crate) type Environment<'call> = CapabilityEnvironment<'call, NoDynamicMetadata, NoHfConfig>;
pub(crate) struct Inputs<'call> {
    pub runtime: &'call BedrockRuntime,
    pub index: usize,
    pub chat: &'call ChatOperation,
    pub call: &'call Completion,
    pub deployment: &'call Deployment,
    // the Claude platform names this call read, or none when it is no platform call
    pub platform: &'call PlatformEnvironment,
}
pub(crate) enum Payload {
    Signed(Signed),
    Body(Body),
}
pub(crate) struct Body {
    pub data: IndexMap<String, Json>,
    pub headers: BTreeMap<String, String>,
    // The handler pops json_mode before the provider transform and hands it to the response converter.
    pub json_mode: Option<bool>,
    pub fake_stream: bool,
    pub warnings: Vec<PlatformWarning>,
}

pub(super) struct CatalogLookup<'call>(pub(super) &'call IndexMap<String, Box<RawValue>>);

impl ModelInfoLookup for CatalogLookup<'_> {
    type Error = ModelRecordError;
#[rustfmt::skip]
    fn bedrock_model_info( &self, model: &str, ) -> impl Future<Output = Result<ModelInfo, Self::Error>> + Send {
        let entries = self.0;
        let found = entries
            .get_key_value(model)
            .or_else(|| entries.get_key_value(&format!("bedrock/{model}")));
        let empty = IndexMap::new();
        // LiteLLM's get_model_info names the cost-map key it matched, and the packaged fallbacks read that key.
        ready(found.map_or(Ok(ModelInfo { fields: empty }), |(key, raw)| -> Result<ModelInfo, ModelRecordError> {
            let mut info = ModelInfo::parse(raw)?;
            info.fields.insert("key".to_owned(), Json::Text(key.clone()));
            Ok(info)
        }))
    }
}

fn content<'call>(input: &'call Inputs<'_>, options: &'call Object) -> ChatContent<'call> {
    let call = input.call;
    ChatContent {
        model: &call.model,
        messages: &input.chat.request.messages,
        optional_params: options,
        provider: Some("bedrock"),
        api_base: call.api_base.as_deref(),
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &input.runtime.environment,
        downloads: &RefuseDownloads,
    }
}

// Only the HTTP composition merges extra_body over the body; Converse nests it in its own transform.
fn http_body(mut body: Body, extra_body: Option<ParamMap>) -> Result<Payload, OperationError> {
    if let Some(extra) = extra_body {
        let fields: IndexMap<String, Json> = convert(extra)?;
        body.data.extend(fields);
    }
    Ok(Payload::Body(body))
}

#[rustfmt::skip]
pub(crate) async fn assemble<'env>( input: &'env Inputs<'_>, shared: &'env AnthropicRuntime, env: &mut Environment<'env>, catalogs: &'env CatalogSources<'env>, ) -> Result<Payload, OperationError> {
    if input.call.native.is_some() {
        return platform(input, shared, env, catalogs, false).boxed().await.map(Payload::Body);
    }
    let mut mapped = mapping::parameters(input, shared, env, catalogs).boxed().await?;
    let fake_stream = if mapped.tag == Tag::Converse {
        false
    } else {
        mapped.optional.shift_remove("fake_stream").map(convert::<_,Option<bool>>).transpose()?.flatten().unwrap_or(false)
    };
    let effective = Inputs { call: &mapped, ..*input };
    let settings = call_settings(&effective, shared);
    #[rustfmt::skip]
    let data = match mapped.tag {
        Tag::Moonshot | Tag::OpenAi | Tag::RuntimeChatCompletions => openai(&effective, shared, env.metadata.resolution.catalog).boxed().await?,
        Tag::Mantle if mapped.target.is_none() => openai(&effective, shared, env.metadata.resolution.catalog).boxed().await?,
        Tag::ClaudePlatform => {
            let body = platform(&effective, shared, env, catalogs, fake_stream).boxed().await?;
            return http_body(body, mapped.extra_body);
        }
        Tag::Qwen3 | Tag::Qwen2 => mapping::qwen(&effective)?,
        Tag::Mantle | Tag::Titan | Tag::Anthropic | Tag::AnthropicClaude
        | Tag::Llama | Tag::DeepSeekR1 | Tag::Ai21 | Tag::Cohere | Tag::Mistral
        | Tag::TwelveLabs | Tag::Nova | Tag::Invoke => {
            invoke(&effective, shared, env, catalogs, settings)
                .boxed().await?
        }
        Tag::Converse => return converse::prepare(&effective, shared, env, catalogs, settings)
            .boxed()
            .await
            .map(Payload::Signed),
        Tag::InvokeAgent | Tag::AgentCore => {
            return Err(unavailable());
        }
    };
    let body = Body { data, headers: mapped.headers, json_mode: mapped.json_mode, fake_stream, warnings: Vec::new() };
    http_body(body, mapped.extra_body)
}

// Direct Mantle uses OpenAI chat content while the Bedrock mantle route uses Claude Invoke.
#[rustfmt::skip]
async fn openai( input: &Inputs<'_>, shared: &AnthropicRuntime, models: &ModelCatalog, ) -> Result<IndexMap<String, Json>, OperationError> {
    let call = input.call;
    let options = convert(&call.optional)?;
    let parent = content(input, &options);
    // Both OpenAI transforms need policy-checked media before they read the message blocks.
    let fetched = parent
        .fetch_media(&shared.fetcher)
        .await
        .map_err(rejected)?;
    let ready = ChatContent {
        downloads: &fetched,
        ..parent
    };

    if call.tag == Tag::Moonshot {
        let catalog = moonshot::Catalog { openai: &input.runtime.catalog, models };
        let body = moonshot::transform_request(&catalog, &ready, Mode::AsyncSubclass)
            .map_err(rejected)?;
        return convert(body);
    }
    if call.tag == Tag::Mantle {
        return convert(
            ready
                .transform(Mode::AsyncSubclass)
                .map_err(rejected)?
                .to_body()
                .map_err(rejected)?,
        );
    }

    let surface = if call.tag == Tag::OpenAi {
        Surface::Invoke
    } else {
        Surface::Runtime
    };
    let body = transform_request(surface, ready, TransformMode::Async, &shared.fetcher)
        .await
        .map_err(rejected)?;
    convert(body)
}

#[rustfmt::skip]
pub(super) fn claude<'call>( input: &'call Inputs<'_>, shared: &'call AnthropicRuntime, ) -> Result<ClaudeInvokeRequest<'call>, OperationError> {
    let call = input.call;
    Ok(ClaudeInvokeRequest {
        model: &call.model,
        messages: convert(&input.chat.request.messages)?,
        optional_params: convert(&call.optional)?,
        litellm_params: convert(&call.metadata)?,
        headers: AnthropicHeaders {
            values: convert(&call.headers)?,
        },
        defaults: &shared.defaults,
        catalog: &shared.catalogs.packaged_snapshot.catalog,
        default_chat_max_tokens: shared.max_tokens,
        modify_params: shared.request_flags.modify_params,
        global_drop_params: input.deployment.global_drop_params,
    })
}

#[rustfmt::skip]
async fn invoke<'env>( input: &Inputs<'_>, shared: &AnthropicRuntime, env: &mut Environment<'env>, catalogs: &CatalogSources<'env>, settings: ConverseSettings<'_>, ) -> Result<IndexMap<String, Json>, OperationError> {
    let (mut template, lookup) = (claude(input, shared)?, CatalogLookup(env.metadata.model_cost));
    template.catalog = env.metadata.resolution.catalog;
    let matrix = shared.beta.matrix().await;
    let prompts = PromptDeps {
        fetcher: &shared.fetcher,
        blocks: &RemoteFileBlocks {
            fetcher: &shared.fetcher,
        },
        new_id: &|| (input.runtime.sources.clock.next_id)().to_string(),
    };
    #[rustfmt::skip]
    let mut sources = TransformSources { environment: env, catalogs, prompts: &prompts,
        matrix: &matrix, lookup: &lookup, packaged: &shared.catalogs.packaged_snapshot.catalog };
    if input.call.tag == Tag::Mantle {
        return convert(
            request::transform_request(&template, &mut sources)
                .await
                .map_err(rejected)?,
        );
    }
    let (mut call, cohere) = invoke_call(input, &template)?;
    let classic = input.runtime.legacy.resolve(input.index, shared.max_tokens);
    #[rustfmt::skip]
    let defaults = Defaults { classic: &classic, cohere: &cohere, prompts: &shared.prompt_factory, now: DateTime::<Utc>::from((input.runtime.sources.now)()) };
    let options = call.optional_params.clone();
    let mut families = Families {
        claude: &template,
        sources,
        nova_settings: settings,
        model_cost: &input.call.price_map,
        remote: &input.runtime.remote,
        openai: &content(input, &options),
    };
    let result = families
        .transform_request(&mut call, &defaults)
        .await
        .map_err(rejected)?;
    convert(result)
}

#[rustfmt::skip]
fn invoke_call( input: &Inputs<'_>, template: &ClaudeInvokeRequest<'_>, ) -> Result<(Call, CohereDefaults), OperationError> {
    let mut call = Call {
        model: input.call.model.clone(),
        messages: convert(&input.chat.request.messages)?,
        optional_params: convert(&input.call.optional)?,
        litellm_params: convert(&template.litellm_params)?,
        headers: input.call.headers.clone(),
    };
    let configured = input.runtime.invoke.resolve(input.index);
    let mut cohere = CohereDefaults::default();
    cohere.update(&configured.cohere).map_err(rejected)?;
    if let Some(alias) = configured.hf_model_name {
        call.litellm_params
            .insert("hf_model_name".to_owned(), convert(alias)?);
    }
    if !input.call.prompts.is_empty() {
        call.litellm_params.insert(
            "custom_prompt_dict".to_owned(),
            convert(&input.call.prompts)?,
        );
    }
    Ok((call, cohere))
}
