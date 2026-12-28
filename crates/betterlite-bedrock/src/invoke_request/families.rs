use super::Call;
use super::defaults::CohereDefaults;
use super::error::{InvokeError, PreparationError};
use super::{classic_body, prepare};
use crate::aws_endpoints::provider::BedrockInvokeProvider as Provider;
use crate::bedrock_model_capabilities::ModelInfoLookup;
use crate::claude_invoke::error::ClaudeInvokeError;
use crate::claude_invoke::request::{
    ClaudeInvokePrepared, ClaudeInvokeRequest, TransformSources,
    transform_request as claude_request,
};
use crate::converse_request::{ConverseMedia, ConverseRequestInput, ConverseSettings};
use crate::event_frames::beta::BetaHeader;
use crate::image_models::params::Params as ImageParams;
use crate::model_routes::ParamMap;
use crate::nova_chat::invoke::transform_request as nova_request;
use crate::openai_invoke::Surface;
use crate::openai_invoke::body::{BodyError, TransformMode, transform_request as openai_request};
use crate::pegasus::prompt::PromptMessage;
use crate::pegasus::request::transform_request as pegasus_request;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_config::sections::bedrock_legacy_models::families::Resolved;
use betterlite_http::user_url::validate::Resolve;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_metadata_resolution::dynamic::DynamicMetadataSource;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::ChatContent;
use betterlite_prompts::anthropic_results::tool_result::FileBlocks;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::bedrock_images::remote::RemoteImage;
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::message_content::Message;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

pub struct Families<'context, 'environment, Source, Transport, Fetcher, Blocks, Ids, Lookup, R>
where
    Source: DynamicMetadataSource,
    Transport: ModelInfoClient,
{
    pub claude: &'context ClaudeInvokeRequest<'context>,
    pub sources:
        TransformSources<'context, 'environment, Source, Transport, Fetcher, Blocks, Ids, Lookup>,
    pub nova_settings: ConverseSettings<'context>,
    pub model_cost: &'context ParamMap,
    pub remote: &'context RemoteImage<R>,
    pub openai: &'context ChatContent<'context>,
}

pub struct Defaults<'context> {
    pub classic: &'context Resolved,
    pub cohere: &'context CohereDefaults,
    pub prompts: &'context PromptFactory,
    pub now: DateTime<Utc>,
}

impl<Source, Transport, Fetcher, Blocks, Ids, Lookup, R>
    Families<'_, '_, Source, Transport, Fetcher, Blocks, Ids, Lookup, R>
where
    Source: DynamicMetadataSource,
    Transport: ModelInfoClient,
    Fetcher: RemoteMediaFetcher + Sync,
    Blocks: FileBlocks + Sync,
    Ids: Fn() -> String + Sync,
    Lookup: ModelInfoLookup,
    R: Resolve,
{
    // The pinned composition: setup, then the classic body, then the four family transforms.
    pub async fn transform_request(
        &mut self,
        call: &mut Call,
        defaults: &Defaults<'_>,
    ) -> Result<Object, InvokeError<Blocks::Failure>> {
        let prepared = prepare(call, defaults.prompts, defaults.now).await?;
        let provider = prepared.provider;
        if let Some(body) = classic_body(call, prepared, defaults.classic, defaults.cohere)? {
            return Ok(body);
        }
        match provider {
            Some(Provider::Anthropic) => {
                Ok(claude(self.claude, &mut self.sources, call).await?.body)
            }
            Some(Provider::Nova) => self.nova(call).await,
            Some(Provider::Openai) => {
                Ok(openai(self.openai, self.sources.prompts.fetcher, call).await?)
            }
            Some(Provider::Twelvelabs) => Ok(Self::pegasus(call)?),
            Some(
                Provider::Ai21
                | Provider::Amazon
                | Provider::Cohere
                | Provider::DeepseekR1
                | Provider::Llama
                | Provider::Meta
                | Provider::Mistral
                | Provider::Qwen2
                | Provider::Qwen3
                | Provider::Stability
                | Provider::Moonshot,
            )
            | None => Err(InvokeError::Preparation(PreparationError::unknown(
                provider,
                &call.model,
            )?)),
        }
    }

    async fn nova(&mut self, call: &mut Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let messages: Vec<Message> = serde_json::from_str(&serde_json::to_string(&call.messages)?)?;
        let mut options: ParamMap =
            serde_json::from_str(&serde_json::to_string(&call.optional_params)?)?;
        let headers: BTreeMap<String, BetaHeader> =
            serde_json::from_str(&serde_json::to_string(&call.headers)?)?;
        let request = ConverseRequestInput {
            model: &call.model,
            messages: &messages,
            optional_params: &mut options,
            litellm_params: Some(&mut call.litellm_params),
            headers: Some(&headers),
            settings: self.nova_settings,
            model_cost: self.model_cost,
            catalogs: self.sources.catalogs,
            lookup: self.sources.lookup,
            packaged: self.sources.packaged,
        };
        let media = ConverseMedia {
            remote: self.remote,
            new_id: self.sources.prompts.new_id,
        };
        let outcome = nova_request(request, media, &mut *self.sources.environment).await?;
        Ok(serde_json::from_str(&serde_json::to_string(
            &outcome.body,
        )?)?)
    }

    fn pegasus(call: &Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let messages: Vec<PromptMessage> =
            serde_json::from_str(&serde_json::to_string(&call.messages)?)?;
        let options: ImageParams =
            serde_json::from_str(&serde_json::to_string(&call.optional_params)?)?;
        let body = pegasus_request(&messages, &options)?;
        Ok(serde_json::from_str(&serde_json::to_string(&body)?)?)
    }
}

async fn claude<Source, Transport, Fetcher, Blocks, Ids, Lookup>(
    base: &ClaudeInvokeRequest<'_>,
    sources: &mut TransformSources<'_, '_, Source, Transport, Fetcher, Blocks, Ids, Lookup>,
    call: &Call,
) -> Result<ClaudeInvokePrepared, ClaudeInvokeError<Blocks::Failure>>
where
    Source: DynamicMetadataSource,
    Transport: ModelInfoClient,
    Fetcher: RemoteMediaFetcher + Sync,
    Blocks: FileBlocks + Sync,
    Ids: Fn() -> String + Sync,
    Lookup: ModelInfoLookup,
{
    let request = ClaudeInvokeRequest {
        model: &call.model,
        messages: serde_json::from_str(&serde_json::to_string(&call.messages)?)?,
        optional_params: serde_json::from_str(&serde_json::to_string(&call.optional_params)?)?,
        litellm_params: serde_json::from_str(&serde_json::to_string(&call.litellm_params)?)?,
        headers: AnthropicHeaders {
            values: call
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        },
        defaults: base.defaults,
        catalog: base.catalog,
        default_chat_max_tokens: base.default_chat_max_tokens,
        modify_params: base.modify_params,
        global_drop_params: base.global_drop_params,
    };
    claude_request(&request, sources).await
}

async fn openai<Fetcher>(
    context: &ChatContent<'_>,
    fetcher: &Fetcher,
    call: &Call,
) -> Result<Object, BodyError>
where
    Fetcher: RemoteMediaFetcher + Sync,
{
    let messages: Vec<ChatMessage> = serde_json::from_str(&serde_json::to_string(&call.messages)?)?;
    let parent = ChatContent {
        model: &call.model,
        messages: &messages,
        optional_params: &call.optional_params,
        provider: context.provider,
        api_base: context.api_base,
        global_api_base: context.global_api_base,
        openai_system_messages_first: context.openai_system_messages_first,
        environment: context.environment,
        downloads: context.downloads,
    };
    openai_request(Surface::Invoke, parent, TransformMode::Sync, fetcher).await
}
