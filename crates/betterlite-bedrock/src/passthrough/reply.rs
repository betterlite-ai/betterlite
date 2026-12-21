use std::collections::BTreeMap;
use std::fmt;

use super::BedrockPassthroughPlan;
use super::error::{PassthroughFailure, ProviderFailure, bedrock_provider_error};
use crate::agentcore_stream::IdSource;
use crate::converse_response::request::OptionalParams;
use crate::invoke_response::InvokeReplyCall;
use crate::qwen_deepseek::reply::{Choice, Message, Reply};
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughTarget, RelayedReply, RelayedResponse,
};
use betterlite_streaming::stream_base_assembly::provider_metadata::ChatConfigSelection;
use betterlite_tokenizer::count::request::Message as TokenizerMessage;
use indexmap::IndexMap;
use num_traits::cast;
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NativeMessage {
    pub role: &'static str,
    pub content: &'static str,
}
pub const LOGGED_MESSAGES: [NativeMessage; 1] = [NativeMessage {
    role: "user",
    content: "no-message-pass-through-endpoint",
}];
// ModelResponse()'s id and creation time, with the one default choice decode_invoke_reply fills in
pub(super) fn chat_seed() -> ChatResponse {
    ChatResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        object: String::from("chat.completion"),
        created: u64::try_from(system_clock()).unwrap_or_default(),
        model: String::new(),
        choices: vec![ChatChoice {
            index: 0,
            message: AssistantMessage {
                role: String::from("assistant"),
                content: None,
                tool_calls: None,
                annotations: None,
                audio: None,
                refusal: None,
                reasoning_content: None,
                provider_specific_fields: MessageProviderFields::default(),
            },
            finish_reason: None,
            logprobs: None,
            provider_specific_fields: BTreeMap::new(),
        }],
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
        extra: IndexMap::new(),
    }
}
// ModelResponse() as the pass-through transforms receive it: one default choice and no usage.
pub(super) fn seeded_reply() -> Reply {
    Reply {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        object: String::from("chat.completion"),
        created: u64::try_from(system_clock()).unwrap_or_default(),
        model: String::new(),
        choices: vec![Choice {
            index: 0,
            message: Message {
                role: String::from("assistant"),
                content: None,
                tool_calls: None,
                provider_specific_fields: None,
            },
            finish_reason: None,
            provider_specific_fields: None,
        }],
        usage: None,
    }
}
pub struct NativeReplyRequest<'request> {
    pub tag: ChatConfigTag,
    pub model: &'request str,
    pub custom_llm_provider: &'request str,
    pub status_code: u16,
    pub body: &'request [u8],
    pub headers: &'request [(String, String)],
    pub request_data: &'request Object,
    pub messages: &'request [NativeMessage],
    pub optional_params: &'request Object,
    pub litellm_params: &'request Object,
    pub api_key: &'request str,
}
// The reencoded inputs every invoke-shaped logging transform reads, owned so the call can borrow them.
pub(super) struct InvokeWire {
    messages: Json,
    counted: Vec<TokenizerMessage>,
    data: IndexMap<String, Json>,
    optional: OptionalParams,
    empty_params: IndexMap<String, Json>,
    empty_mappings: IndexMap<String, String>,
}
impl InvokeWire {
    pub(super) fn new(source: &NativeReplyRequest<'_>) -> Result<Self, Box<ProviderError>> {
        let messages: Json = reencoded(source.messages)?;
        let counted: Vec<TokenizerMessage> = reencoded(&messages)?;
        Ok(Self {
            messages,
            counted,
            data: reencoded(source.request_data)?,
            optional: OptionalParams::default(),
            empty_params: IndexMap::new(),
            empty_mappings: IndexMap::new(),
        })
    }

    // The invoke call the provider transforms receive, over the empty optional params the pass-through logging passes.
    pub(super) fn call<'wire, 'log, 'env>(
        &'wire self,
        source: &'wire NativeReplyRequest<'_>,
        ids: &'wire dyn IdSource,
        log: LogContext<'log, 'env>,
    ) -> InvokeReplyCall<'wire, 'log, 'env> {
        InvokeReplyCall {
            model: source.model,
            messages: &self.messages,
            counted_messages: &self.counted,
            request_data: &self.data,
            optional_params: &self.empty_params,
            optional: &self.optional,
            litellm_params: &self.empty_params,
            tool_name_mappings: &self.empty_mappings,
            json_mode: None,
            disable_add_prefix_to_prompt: false,
            now: cast::<i64, f64>(system_clock()).unwrap_or_default(),
            ids,
            log,
        }
    }
}
pub trait NativeReplyTransform: Sync {
    fn transform(&self, request: &NativeReplyRequest<'_>) -> Result<Json, Box<ProviderError>>;

    // The pass-through reply route hands the transform the logging object the call logs through.
    fn transform_logged(
        &self,
        request: &NativeReplyRequest<'_>,
        _logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Json, Box<ProviderError>> {
        self.transform(request)
    }
}
// The two services the reply path needs: the config the invoke/ or converse/ model names, and the transform that runs it
pub struct ReplyPorts<'services> {
    pub selector: &'services dyn ChatConfigSelection,
    pub transform: &'services dyn NativeReplyTransform,
}
fn resolved_tag(
    ports: &ReplyPorts<'_>,
    target: &PassthroughTarget<'_>,
) -> Result<Option<ChatConfigTag>, PassthroughFailure> {
    let chat_config_model = if target.endpoint.contains("invoke") {
        format!("invoke/{}", target.model)
    } else if target.endpoint.contains("converse") {
        format!("converse/{}", target.model)
    } else {
        return Ok(None);
    };
    let provider = target
        .custom_llm_provider
        .parse::<ProviderId>()
        .map_err(|_error| PassthroughFailure::UnknownProvider {
            provider: target.custom_llm_provider.to_owned(),
        })?;
    let tag = ports
        .selector
        .select_chat_config(&chat_config_model, provider)?;
    tag.map(Some)
        .ok_or_else(|| PassthroughFailure::NoProviderConfig {
            model: target.model.to_owned(),
        })
}
// The logged pseudo request both reply routes hand their transform.
const fn reply_request<'request>(
    tag: ChatConfigTag,
    target: &'request PassthroughTarget<'_>,
    reply: RelayedReply<'request>,
    request_data: &'request Object,
    empty: &'request Object,
) -> NativeReplyRequest<'request> {
    NativeReplyRequest {
        tag,
        model: target.model,
        custom_llm_provider: target.custom_llm_provider,
        status_code: reply.response.status_code,
        body: reply.response.body,
        headers: reply.headers,
        request_data,
        messages: &LOGGED_MESSAGES,
        optional_params: empty,
        litellm_params: empty,
        api_key: "",
    }
}
impl ReplyPorts<'_> {
    // The port's reply route: the transform writes its record on the logging object the call passes.
    pub fn logged_reply(
        &self,
        target: &PassthroughTarget<'_>,
        reply: RelayedReply<'_>,
        request_data: &Object,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Option<Json>, PassthroughFailure> {
        let Some(tag) = resolved_tag(self, target)? else {
            return Ok(None);
        };
        let empty = Object::new();
        let request = reply_request(tag, target, reply, request_data, &empty);
        self.transform
            .transform_logged(&request, logging_obj)
            .map(Some)
            .map_err(|error| PassthroughFailure::Reply(ProviderFailure(error)))
    }
}
// The plan-level reply route the oracle helper modules call with their plans; it runs the transform without a logging object.
pub fn logged_reply(
    plan: &BedrockPassthroughPlan<'_>,
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
) -> Result<Option<Json>, PassthroughFailure> {
    let ports = ReplyPorts {
        selector: plan.selector,
        transform: plan.transform,
    };
    let Some(tag) = resolved_tag(&ports, target)? else {
        return Ok(None);
    };
    let empty = Object::new();
    let reply = RelayedReply {
        response,
        headers: &[],
    };
    let request = reply_request(tag, target, reply, request_data, &empty);
    ports
        .transform
        .transform(&request)
        .map(Some)
        .map_err(|error| PassthroughFailure::Reply(ProviderFailure(error)))
}
// The logged pseudo message and the request data cross between wire shapes through their own serde forms.
pub(super) fn reencoded<Source, Output>(source: &Source) -> Result<Output, Box<ProviderError>>
where
    Source: Serialize + ?Sized,
    Output: DeserializeOwned,
{
    serde_json::to_value(source)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(reply_error(
                None,
                &format!("the Bedrock reply could not be serialized: {error}"),
            ))
        })
}
pub(super) fn transform_failed(status: Option<u16>, error: &dyn fmt::Display) -> ProviderError {
    reply_error(
        status,
        &format!("the Bedrock reply transform failed: {error}"),
    )
}
pub(super) fn reply_error(status: Option<u16>, message: &str) -> ProviderError {
    let mut error = bedrock_provider_error(message, status.unwrap_or(500), &Headers::new());
    error.status_code_is_synthesized = status.is_none();
    error
}
// A config the pass-through call never rides refuses the reply by name, as the provider config map refuses an unknown model
pub(super) fn unsupported(class_name: &str) -> ProviderError {
    reply_error(
        None,
        &format!("the {class_name} config cannot log a pass-through reply"),
    )
}
