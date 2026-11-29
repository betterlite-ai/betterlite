use super::error::{PassthroughFailure, ProviderFailure};
use crate::converse_response::wire::ModelResponse;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughLogging, PassthroughTarget, RelayedResponse,
};
use betterlite_streaming::stream_base_assembly::provider_metadata::ChatConfigSelection;
use serde::Serialize;
use std::collections::BTreeMap;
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
                provider_specific_fields: MessageProviderFields::default(),
            },
            finish_reason: None,
            logprobs: None,
            provider_specific_fields: BTreeMap::new(),
        }],
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
    }
}
// The supplied ModelResponse() for the converse transform keeps its invented id and object; the transform fills the rest.
pub(super) fn seeded_envelope() -> ModelResponse {
    ModelResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4()),
        created: 0,
        model: String::new(),
        object: String::from("chat.completion"),
        system_fingerprint: None,
        choices: Vec::new(),
        usage: None,
        service_tier: None,
        trace: None,
    }
}
pub struct NativeReplyRequest<'request> {
    pub tag: ChatConfigTag,
    pub model: &'request str,
    pub custom_llm_provider: &'request str,
    pub status_code: u16,
    pub body: &'request [u8],
    pub request_data: &'request Object,
    pub messages: &'request [NativeMessage],
    pub optional_params: &'request Object,
    pub litellm_params: &'request Object,
    pub api_key: &'request str,
}
pub trait NativeReplyTransform: Sync {
    fn transform(
        &self,
        request: &NativeReplyRequest<'_>,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Json, Box<ProviderError>>;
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
pub fn logged_reply(
    ports: &ReplyPorts<'_>,
    target: &PassthroughTarget<'_>,
    response: &RelayedResponse<'_>,
    request_data: &Object,
    logging_obj: &mut dyn PassthroughLogging,
) -> Result<Option<Json>, PassthroughFailure> {
    let Some(tag) = resolved_tag(ports, target)? else {
        return Ok(None);
    };
    let request = NativeReplyRequest {
        tag,
        model: target.model,
        custom_llm_provider: target.custom_llm_provider,
        status_code: response.status_code,
        body: response.body,
        request_data,
        messages: &LOGGED_MESSAGES,
        optional_params: &Object::new(),
        litellm_params: &Object::new(),
        api_key: "",
    };
    ports
        .transform
        .transform(&request, logging_obj)
        .map(Some)
        .map_err(|error| PassthroughFailure::Reply(ProviderFailure(error)))
}
