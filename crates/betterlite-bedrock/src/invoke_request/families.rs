use super::Call;
use super::defaults::CohereDefaults;
use super::error::{InvokeError, PreparationError};
use super::{classic_body, prepare};
use crate::aws_endpoints::provider::BedrockInvokeProvider as Provider;
use crate::bedrock_model_capabilities::ModelInfoLookup;
use crate::claude_invoke::request::{
    ClaudeInvokeRequest, TransformSources, transform_request as claude_request,
};
use crate::converse_request::{ConverseMedia, ConverseRequestInput, ConverseSettings};
use crate::event_frames::beta::BetaHeader;
use crate::image_models::params::Params as ImageParams;
use crate::model_routes::ParamMap;
use crate::nova_chat::invoke::transform_request as nova_request;
use crate::openai_invoke::Surface;
use crate::openai_invoke::body::{TransformMode, transform_request as openai_request};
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
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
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
            Some(Provider::Anthropic) => self.claude(call).await,
            Some(Provider::Nova) => self.nova(call).await,
            Some(Provider::Openai) => self.openai(call).await,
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

    async fn claude(&mut self, call: &Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let request = ClaudeInvokeRequest {
            model: &call.model,
            messages: convert(&call.messages)?,
            optional_params: convert(&call.optional_params)?,
            litellm_params: convert(&call.litellm_params)?,
            headers: AnthropicHeaders {
                values: call
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
            },
            defaults: self.claude.defaults,
            catalog: self.claude.catalog,
            default_chat_max_tokens: self.claude.default_chat_max_tokens,
            modify_params: self.claude.modify_params,
            global_drop_params: self.claude.global_drop_params,
        };
        Ok(claude_request(&request, &mut self.sources).await?.body)
    }

    async fn nova(&mut self, call: &mut Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let messages = convert(&call.messages)?;
        let mut options: ParamMap = convert(&call.optional_params)?;
        let headers: BTreeMap<String, BetaHeader> = convert(&call.headers)?;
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
        Ok(convert(&outcome.body)?)
    }

    async fn openai(&mut self, call: &Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let messages: Vec<ChatMessage> = convert(&call.messages)?;
        let parent = ChatContent {
            model: &call.model,
            messages: &messages,
            optional_params: &call.optional_params,
            provider: self.openai.provider,
            api_base: self.openai.api_base,
            global_api_base: self.openai.global_api_base,
            openai_system_messages_first: self.openai.openai_system_messages_first,
            environment: self.openai.environment,
            downloads: self.openai.downloads,
        };
        Ok(openai_request(
            Surface::Invoke,
            parent,
            TransformMode::Sync,
            self.sources.prompts.fetcher,
        )
        .await?)
    }

    fn pegasus(call: &Call) -> Result<Object, InvokeError<Blocks::Failure>> {
        let messages: Vec<PromptMessage> = convert(&call.messages)?;
        let options: ImageParams = convert(&call.optional_params)?;
        let body = pegasus_request(&messages, &options)?;
        Ok(convert(&body)?)
    }
}

fn convert<T: Serialize, Output: DeserializeOwned>(input: &T) -> Result<Output, serde_json::Error> {
    let encoded = serde_json::to_string(input)?;
    serde_json::from_str(&encoded)
}
