use super::reply::{
    InvokeWire, NativeReplyRequest, NativeReplyTransform, chat_seed, reencoded, reply_error,
    seeded_reply, transform_failed, unsupported,
};
use crate::agentcore_stream::UuidV4;
use crate::converse_response::request::{OptionalParams, RawReply, ReplyRequest};
use crate::converse_response::transform::{
    TransformCall, transform_response as converse_transform_response,
};
use crate::converse_response::wire::ModelResponse;
use crate::invoke_response::{InvokeReply, InvokeReplyCall, RawInvokeReply, decode_invoke_reply};
use crate::qwen_deepseek::{
    QwenProjection, decode_deepseek_reply, extract_moonshot_reasoning, transform_qwen_response,
};
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::context::LogContext;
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
use betterlite_openai::passthrough::transformation::types::PassthroughLogging;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use chrono::Utc;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use std::time::SystemTime;
const SINK: TracingSink = TracingSink;
const PENDING_REPLY: &str = "the reply transform did not finish in one poll";
// The transform an invoke-shaped tag runs, since each reads the same decoded call differently.
#[derive(Clone, Copy)]
enum InvokeShape {
    Reply,
    DeepSeek,
    Qwen(QwenProjection),
}
impl InvokeShape {
    fn decode(
        self,
        call: InvokeReplyCall<'_, '_, '_>,
        raw: &RawInvokeReply<'_>,
        counter: &CollectedCounter,
    ) -> Result<Json, Box<ProviderError>> {
        match self {
            Self::Reply => {
                let pending = decode_invoke_reply(call, raw, chat_seed(), counter, counter);
                let Some(decoded) = pending.now_or_never() else {
                    return Err(Box::new(reply_error(None, PENDING_REPLY)));
                };
                match decoded {
                    Ok(reply) => converted(&reply),
                    Err(error) => Err(Box::new(transform_failed(None, &error))),
                }
            }
            Self::DeepSeek => {
                let pending = decode_deepseek_reply(call, raw, seeded_reply(), counter, counter);
                let Some(decoded) = pending.now_or_never() else {
                    return Err(Box::new(reply_error(None, PENDING_REPLY)));
                };
                match decoded {
                    Ok(reply) => reencoded(&reply),
                    Err(error) => Err(Box::new(transform_failed(None, &error))),
                }
            }
            Self::Qwen(projection) => {
                match transform_qwen_response(projection, call, raw, seeded_reply()) {
                    Ok(reply) => reencoded(&reply),
                    Err(error) => Err(Box::new(transform_failed(None, &error))),
                }
            }
        }
    }
}
// The reply transform LiteLLM's pass-through logging runs over the provider config's own transform_response
pub struct PassthroughReplyTransform {
    pub redactor: Redactor,
    pub counter: CollectedCounter,
}
impl NativeReplyTransform for PassthroughReplyTransform {
    // The plan-level reply route carries no logging object, so the transform cannot write its record there.
    fn transform(&self, _request: &NativeReplyRequest<'_>) -> Result<Json, Box<ProviderError>> {
        Err(Box::new(reply_error(
            None,
            "the Bedrock reply could not be logged: the reply route carried no logging object",
        )))
    }

    fn transform_logged(
        &self,
        request: &NativeReplyRequest<'_>,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Json, Box<ProviderError>> {
        let state = logging_obj.logging_state().ok_or_else(|| {
            Box::new(reply_error(
                None,
                "the Bedrock reply could not be logged: the logging object carries no state",
            ))
        })?;
        let environment = prepost_environment(&self.redactor);
        self.dispatch(
            request,
            LogContext {
                state,
                env: &environment,
            },
        )
    }
}
impl PassthroughReplyTransform {
    // The Bedrock Mantle chat config is an OpenAILikeChatConfig; other tags cannot ride an invoke/ or converse/ model
    fn dispatch(
        &self,
        request: &NativeReplyRequest<'_>,
        log: LogContext<'_, '_>,
    ) -> Result<Json, Box<ProviderError>> {
        if request.tag == ChatConfigTag::BedrockMantleChat {
            return Self::compatible_reply(request, log.state, log.env);
        }
        let ChatConfigTag::Bedrock(tag) = request.tag else {
            return Err(Box::new(unsupported(request.tag.class_name())));
        };
        match tag {
            BedrockChatConfigTag::Converse => self.converse_reply(request, log),
            BedrockChatConfigTag::Moonshot => Self::moonshot_reply(request, log.state, log.env),
            BedrockChatConfigTag::DeepSeekR1 => {
                self.invoke_reply(request, log, InvokeShape::DeepSeek)
            }
            BedrockChatConfigTag::Qwen3 => {
                self.invoke_reply(request, log, InvokeShape::Qwen(QwenProjection::Qwen3))
            }
            BedrockChatConfigTag::Qwen2 => {
                self.invoke_reply(request, log, InvokeShape::Qwen(QwenProjection::Qwen2))
            }
            BedrockChatConfigTag::Titan
            | BedrockChatConfigTag::Anthropic
            | BedrockChatConfigTag::AnthropicClaude
            | BedrockChatConfigTag::Llama
            | BedrockChatConfigTag::Ai21
            | BedrockChatConfigTag::Cohere
            | BedrockChatConfigTag::Mistral
            | BedrockChatConfigTag::TwelveLabs
            | BedrockChatConfigTag::Nova
            | BedrockChatConfigTag::Invoke => self.invoke_reply(request, log, InvokeShape::Reply),
            BedrockChatConfigTag::ClaudePlatform
            | BedrockChatConfigTag::OpenAi
            | BedrockChatConfigTag::RuntimeChatCompletions
            | BedrockChatConfigTag::InvokeAgent
            | BedrockChatConfigTag::AgentCore
            | BedrockChatConfigTag::Mantle => Err(Box::new(unsupported(tag.class_name()))),
        }
    }

    // AmazonConverseConfig.transform_response over the logged pseudo message and the empty optional params
    fn converse_reply(
        &self,
        request: &NativeReplyRequest<'_>,
        log: LogContext<'_, '_>,
    ) -> Result<Json, Box<ProviderError>> {
        let messages: Json = reencoded(request.messages)?;
        let optional = OptionalParams::default();
        let mappings: IndexMap<String, String> = IndexMap::new();
        let reply = RawReply {
            headers: &[],
            body: request.body,
        };
        let ids = UuidV4;
        let transformed = converse_transform_response(
            TransformCall {
                request: ReplyRequest {
                    model: request.model,
                    messages: &messages,
                    data: RawBody::Object(reencoded(request.request_data)?),
                    json_mode: None,
                    optional: &optional,
                    tool_name_mappings: &mappings,
                },
                log,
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

    // The invoke tags share one decoded call, and each reads it through its own provider transform
    fn invoke_reply(
        &self,
        source: &NativeReplyRequest<'_>,
        logging: LogContext<'_, '_>,
        shape: InvokeShape,
    ) -> Result<Json, Box<ProviderError>> {
        let wire = InvokeWire::new(source)?;
        let ids = UuidV4;
        let raw = RawInvokeReply {
            status: source.status_code,
            headers: source.headers,
            body: source.body,
        };
        let call = wire.call(source, &ids, logging);
        // the bundled counter answers at once, so a future still pending here holds nothing
        shape.decode(call, &raw, &self.counter)
    }

    // BedrockMantleChatConfig is an OpenAILikeChatConfig and a Moonshot invoke reply is OpenAI-shaped: both parse through the compatible wire
    fn compatible_reply(
        source: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let settings = ReplyOptions {
            json_mode: false,
            provider: None,
            base_model: None,
            identifier: NEW_ID,
            clock: system_clock,
        };
        let logged = LogInput {
            messages: reencoded(source.messages)?,
            data: RawBody::Object(reencoded(source.request_data)?),
        };
        let answer = compatible_transform_response(source.body, &settings, state, env, logged)
            .map_err(|error| Box::new(transform_failed(None, &error)))?;
        reencoded(&answer.response)
    }

    // AmazonMoonshotConfig.transform_response: the compatible wire parse, then each choice's <reasoning> block moves out
    fn moonshot_reply(
        source: &NativeReplyRequest<'_>,
        state: &mut LoggingState,
        env: &PrePostEnv<'_>,
    ) -> Result<Json, Box<ProviderError>> {
        let mut reply = Self::compatible_reply(source, state, env)?;
        extract_moonshot_reasoning(&mut reply);
        Ok(reply)
    }
}
// The converse transform's ModelResponse() seed takes the invoke seed's invented id and object; the transform fills the rest.
fn seeded_envelope() -> ModelResponse {
    let seed = seeded_reply();
    ModelResponse {
        id: seed.id,
        created: 0,
        model: String::new(),
        object: seed.object,
        system_fingerprint: None,
        choices: Vec::new(),
        usage: None,
        service_tier: None,
        trace: None,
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
