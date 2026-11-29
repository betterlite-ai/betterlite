use super::error::bedrock_provider_error;
use super::reply::{NativeReplyRequest, NativeReplyTransform, chat_seed, seeded_envelope};
use crate::agentcore_stream::UuidV4;
use crate::converse_response::request::{OptionalParams, RawReply, ReplyRequest};
use crate::converse_response::transform::{
    TransformCall, transform_response as converse_transform_response,
};
use crate::image_call::plan::LogContext;
use crate::invoke_response::{InvokeReply, InvokeReplyCall, RawInvokeReply, decode_invoke_reply};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::compatible_wire::{
    LogInput, NEW_ID, ReplyOptions, system_clock,
    transform_response as compatible_transform_response,
};
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::passthrough::transformation::types::PassthroughLogging;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::count::request::Message as TokenizerMessage;
use chrono::Utc;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use num_traits::cast;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::time::SystemTime;
const SINK: TracingSink = TracingSink;
// The reply transform LiteLLM's pass-through logging runs over the provider config's own transform_response
pub struct PassthroughReplyTransform {
    pub redactor: Redactor,
    pub counter: CollectedCounter,
}
impl NativeReplyTransform for PassthroughReplyTransform {
    fn transform(
        &self,
        request: &NativeReplyRequest<'_>,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Json, Box<ProviderError>> {
        let state = logging_obj.logging_state().ok_or_else(|| {
            Box::new(reply_error(
                None,
                String::from(
                    "the Bedrock reply could not be logged: the logging object carries no state",
                ),
            ))
        })?;
        let environment = prepost_environment(&self.redactor);
        self.dispatch(request, state, &environment)
    }
}
impl PassthroughReplyTransform {
    // The Bedrock Mantle chat config is an OpenAILikeChatConfig; other tags cannot ride an invoke/ or converse/ model
    fn dispatch(
        &self,
        request: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        environment: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let ChatConfigTag::Bedrock(tag) = request.tag else {
            if request.tag == ChatConfigTag::BedrockMantleChat {
                return self.mantle_reply(request, state, environment);
            }
            let class_name = request.tag.class_name();
            return Err(Box::new(reply_error(
                None,
                format!("the {class_name} config cannot log a pass-through reply"),
            )));
        };
        self.bedrock_reply(tag, request, state, environment)
    }

    // The Bedrock config the tag names runs its own transform_response over the reply
    fn bedrock_reply(
        &self,
        tag: BedrockChatConfigTag,
        request: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        environment: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        match tag {
            BedrockChatConfigTag::Converse => self.converse_reply(request, state, environment),
            BedrockChatConfigTag::Titan
            | BedrockChatConfigTag::Anthropic
            | BedrockChatConfigTag::AnthropicClaude
            | BedrockChatConfigTag::Llama
            | BedrockChatConfigTag::Ai21
            | BedrockChatConfigTag::Cohere
            | BedrockChatConfigTag::Mistral
            | BedrockChatConfigTag::TwelveLabs
            | BedrockChatConfigTag::Moonshot
            | BedrockChatConfigTag::DeepSeekR1
            | BedrockChatConfigTag::Qwen3
            | BedrockChatConfigTag::Qwen2
            | BedrockChatConfigTag::Nova
            | BedrockChatConfigTag::Invoke => self.invoke_reply(request, state, environment),
            BedrockChatConfigTag::ClaudePlatform
            | BedrockChatConfigTag::OpenAi
            | BedrockChatConfigTag::RuntimeChatCompletions
            | BedrockChatConfigTag::InvokeAgent
            | BedrockChatConfigTag::AgentCore
            | BedrockChatConfigTag::Mantle => {
                let class_name = tag.class_name();
                Err(Box::new(reply_error(
                    None,
                    format!("the {class_name} config cannot log a pass-through reply"),
                )))
            }
        }
    }

    // AmazonConverseConfig.transform_response over the logged pseudo message and the empty optional params
    fn converse_reply(
        &self,
        request: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        environment: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let messages: Json = reencoded(request.messages)?;
        let optional = OptionalParams::default();
        let mappings: IndexMap<String, String> = IndexMap::new();
        let parts = ReplyRequest {
            model: request.model,
            messages: &messages,
            data: RawBody::Object(reencoded(request.request_data)?),
            json_mode: None,
            optional: &optional,
            tool_name_mappings: &mappings,
        };
        let reply = RawReply {
            headers: &[],
            body: request.body,
        };
        let ids = UuidV4;
        let transformed = converse_transform_response(
            TransformCall {
                request: parts,
                log: LogContext {
                    state,
                    env: environment,
                },
                now: SystemTime::now(),
            },
            &reply,
            seeded_envelope(),
            &ids,
            &self.counter,
        );
        match transformed {
            Ok(response) => reencoded(&response),
            Err(error) => Err(Box::new(transform_failed(error.status(), &error))),
        }
    }

    // The invoke configs all decode through decode_invoke_reply, as the live invoke path does
    fn invoke_reply(
        &self,
        request: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        environment: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let messages: Json = reencoded(request.messages)?;
        let counted: Vec<TokenizerMessage> = reencoded(request.messages)?;
        let data: IndexMap<String, Json> = reencoded(request.request_data)?;
        let optional = OptionalParams::default();
        let empty_params: IndexMap<String, Json> = IndexMap::new();
        let empty_mappings: IndexMap<String, String> = IndexMap::new();
        let ids = UuidV4;
        let raw = RawInvokeReply {
            status: request.status_code,
            headers: &[],
            body: request.body,
        };
        let call = InvokeReplyCall {
            model: request.model,
            messages: &messages,
            counted_messages: &counted,
            request_data: &data,
            optional_params: &empty_params,
            optional: &optional,
            litellm_params: &empty_params,
            tool_name_mappings: &empty_mappings,
            json_mode: None,
            disable_add_prefix_to_prompt: false,
            now: cast::<i64, f64>(system_clock()).unwrap_or_default(),
            ids: &ids,
            log: LogContext {
                state,
                env: environment,
            },
        };
        let pending = decode_invoke_reply(call, &raw, chat_seed(), &self.counter, &self.counter);
        // the bundled counter answers at once, so a future still pending here holds nothing
        let Some(decoded) = pending.now_or_never() else {
            let message = String::from("the reply transform did not finish in one poll");
            return Err(Box::new(reply_error(None, message)));
        };
        converted(&decoded)
    }

    // BedrockMantleChatConfig is an OpenAILikeChatConfig: the reply is already a chat.completion body
    fn mantle_reply(
        &self,
        request: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        environment: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let options = ReplyOptions {
            json_mode: false,
            provider: None,
            base_model: None,
            identifier: NEW_ID,
            clock: system_clock,
        };
        let input = LogInput {
            messages: reencoded(request.messages)?,
            data: RawBody::Object(reencoded(request.request_data)?),
        };
        let reply =
            compatible_transform_response(request.body, &options, state, environment, input)
                .map_err(|error| Box::new(transform_failed(None, &error)))?;
        reencoded(&reply.response)
    }
}
// Every invoke reply variant's own serde form is the logged ModelResponse
fn converted(reply: &InvokeReply) -> Result<Json, Box<ProviderError>> {
    match reply {
        InvokeReply::Chat(chat) => reencoded(chat),
        InvokeReply::Anthropic(envelope) => reencoded(envelope),
        InvokeReply::Nova(response) => reencoded(response),
        InvokeReply::Pegasus(response) => reencoded(response),
    }
}
fn prepost_environment(redactor: &Redactor) -> PrePostEnv<'_> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &SINK,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    }
}
// The logged pseudo message and the request data cross between wire shapes through their own serde forms.
fn reencoded<Source, Output>(source: &Source) -> Result<Output, Box<ProviderError>>
where
    Source: Serialize,
    Output: DeserializeOwned,
{
    serde_json::to_value(source)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(reply_error(
                None,
                format!("the Bedrock reply could not be serialized: {error}"),
            ))
        })
}
fn transform_failed(status: Option<u16>, error: &dyn fmt::Display) -> ProviderError {
    reply_error(
        status,
        format!("the Bedrock reply transform failed: {error}"),
    )
}
fn reply_error(status: Option<u16>, message: String) -> ProviderError {
    let mut error = bedrock_provider_error(&message, status.unwrap_or(500), &Headers::new());
    error.status_code_is_synthesized = status.is_none();
    error
}
