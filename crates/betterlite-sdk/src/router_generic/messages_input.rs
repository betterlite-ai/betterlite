use betterlite_core::api::messages_native_call::records::{
    CallSettings, IS_ASYNC_KEY, MessagesNativeCallInput, MessagesNativeRequest,
};
use betterlite_models::decisions::Json;

use super::support::take_argument;
use super::{CUSTOM_LLM_PROVIDER, MESSAGES, MODEL};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;

const API_BASE: &str = "api_base";
const API_KEY: &str = "api_key";
const CLIENT: &str = "client";
const CONTAINER: &str = "container";
const MAX_TOKENS: &str = "max_tokens";
const METADATA: &str = "metadata";
const STOP_SEQUENCES: &str = "stop_sequences";
const STREAM: &str = "stream";
const SYSTEM: &str = "system";
const TEMPERATURE: &str = "temperature";
const THINKING: &str = "thinking";
const TOOL_CHOICE: &str = "tool_choice";
const TOOLS: &str = "tools";
const TOP_K: &str = "top_k";
const TOP_P: &str = "top_p";

// The typed request anthropic_messages declares; every other key is a caller extra the handler forwards.
pub(super) fn messages_input(
    mut args: RequestMap,
) -> Result<MessagesNativeCallInput, GenericError> {
    args.shift_remove(CLIENT);
    let request = MessagesNativeRequest {
        model: take_argument(&mut args, MODEL)?,
        messages: take_argument(&mut args, MESSAGES)?,
        max_tokens: take_argument(&mut args, MAX_TOKENS)?,
        metadata: take_argument(&mut args, METADATA)?,
        stop_sequences: take_argument(&mut args, STOP_SEQUENCES)?,
        stream: take_argument(&mut args, STREAM)?,
        system: take_argument(&mut args, SYSTEM)?,
        temperature: take_argument(&mut args, TEMPERATURE)?,
        thinking: take_argument(&mut args, THINKING)?,
        tool_choice: take_argument(&mut args, TOOL_CHOICE)?,
        tools: take_argument(&mut args, TOOLS)?,
        top_k: take_argument(&mut args, TOP_K)?,
        top_p: take_argument(&mut args, TOP_P)?,
        container: take_argument(&mut args, CONTAINER)?,
        api_base: take_argument(&mut args, API_BASE)?,
        custom_llm_provider: take_argument(&mut args, CUSTOM_LLM_PROVIDER)?,
        presanitized: false,
        api_key: take_argument(&mut args, API_KEY)?,
        client: None,
    };
    // anthropic_messages sets is_async before the handler runs, and a caller's value never replaces it.
    args.insert(String::from(IS_ASYNC_KEY), Json::Bool(true));
    Ok(MessagesNativeCallInput {
        request,
        settings: CallSettings::default(),
        forwarded: args,
    })
}
