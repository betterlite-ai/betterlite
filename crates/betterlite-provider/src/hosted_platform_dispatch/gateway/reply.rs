use std::collections::BTreeMap;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::{ChatResponse, ChatUsage};
use betterlite_openai::compatible_wire::error::CompatibleWireError;
use betterlite_openai::compatible_wire::{
    NEW_ID, ReplyOptions, decode_compatible_chat_reply, system_clock,
};
use betterlite_openai::fireworks_ai_chat::reply::{ReplyInput, transform_response as fireworks};
use betterlite_openai::groq_chat::reply::transform_response as groq;
use betterlite_openai::perplexity_chat::with_perplexity_fields;
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::IndexMap;
use serde_json::Value;

use crate::operation::{ChatCompletion, OperationError, OperationResult, success};

use super::params;
use super::{HostedAnswer, HostedPlatform, HostedPlatformPrepared};

// ModelResponse's own fields, which never travel through setattr into the reply's extras.
const RESPONSE_KEYS: [&str; 8] = [
    "id",
    "created",
    "model",
    "object",
    "system_fingerprint",
    "choices",
    "usage",
    "service_tier",
];

// Usage's named parameters, which its constructor consumes instead of setting through kwargs.
const USAGE_KEYS: [&str; 6] = [
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "reasoning_tokens",
    "prompt_tokens_details",
    "completion_tokens_details",
];

const OPTIONS: ReplyOptions<'static> = ReplyOptions {
    json_mode: false,
    provider: None,
    base_model: None,
    identifier: NEW_ID,
    clock: system_clock,
};

// convert_to_model_response_object: the provider transform, then the keys ModelResponse does not name.
pub(super) fn decode(
    sent: &HostedPlatformPrepared,
    response: UpstreamResponse,
) -> Result<OperationResult, OperationError> {
    let checked = success(response)?;
    let raw: Json =
        serde_json::from_slice(&checked.body).map_err(|source| OperationError::Decode {
            operation: "chat",
            source,
        })?;
    let mut usage_source = raw.clone();
    let mut reply = match sent.platform {
        HostedPlatform::FireworksAi => fireworks_reply(sent, &checked)?,
        HostedPlatform::Groq => groq_reply(&checked)?,
        // under the experimental handler PerplexityChatConfig.transform_response runs before the read
        HostedPlatform::Perplexity if sent.experimental_handler => {
            let value = experimental_reply(&raw, &checked.body)?;
            usage_source =
                serde_json::from_value(value.clone()).map_err(|source| OperationError::Decode {
                    operation: "chat",
                    source,
                })?;
            serde_json::from_value(value).map_err(|source| OperationError::Decode {
                operation: "chat",
                source,
            })?
        }
        HostedPlatform::TogetherAi
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => compatible(&checked.body)?,
    };
    fill_extras(&raw, &mut reply)?;
    fill_usage(&usage_source, &mut reply.usage)?;
    let client = sent.chat.client_model.as_deref();
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        reply.for_client(client),
    ))))
}

fn compatible(body: &[u8]) -> Result<ChatResponse, OperationError> {
    decode_compatible_chat_reply(body, &OPTIONS)
        .map(|reply| reply.response)
        .map_err(|error| match error {
            CompatibleWireError::Json(source) | CompatibleWireError::Reply(source) => {
                OperationError::Decode {
                    operation: "chat",
                    source,
                }
            }
        })
}

// PerplexityChatConfig.transform_response: the compatible read, every usage key Usage keeps, then the handler's fields.
fn experimental_reply(raw: &Json, body: &[u8]) -> Result<Value, OperationError> {
    let mut reply = serde_json::to_value(compatible(body)?)
        .map_err(|source| OperationError::Encode { source })?;
    keep_raw_usage(&mut reply, raw)?;
    Ok(with_perplexity_fields(reply, body))
}

// Usage(**usage) keeps every key its named parameters do not consume, so the transformed reply carries them too.
fn keep_raw_usage(reply: &mut Value, raw: &Json) -> Result<(), OperationError> {
    let Some(Json::Object(raw_reply)) = raw.as_object() else {
        return Ok(());
    };
    let Some(Json::Object(raw_usage)) = raw_reply.get("usage") else {
        return Ok(());
    };
    let Some(Value::Object(usage)) = reply
        .as_object_mut()
        .and_then(|fields| fields.get_mut("usage"))
    else {
        return Ok(());
    };
    let Value::Object(mut kept) =
        serde_json::to_value(raw_usage).map_err(|source| OperationError::Encode { source })?
    else {
        return Ok(());
    };
    // the compatible read has already normalized the reply's counts, so they win over the raw ones
    kept.append(usage);
    *usage = kept;
    Ok(())
}

fn fireworks_reply(
    sent: &HostedPlatformPrepared,
    checked: &UpstreamResponse,
) -> Result<ChatResponse, OperationError> {
    let headers: IndexMap<String, String> = checked
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let tools = match &sent.answer {
        HostedAnswer::Chat { tools, .. } => tools.as_ref(),
        HostedAnswer::Embedding => None,
    };
    fireworks(&ReplyInput {
        status: checked.status,
        headers: &headers,
        body: &checked.body,
        tools,
        identifier: NEW_ID,
        clock: system_clock,
    })
    .map(|reply| reply.response)
    .map_err(|error| params::provider_error(error.status_code().unwrap_or(500), error.to_string()))
}

fn groq_reply(checked: &UpstreamResponse) -> Result<ChatResponse, OperationError> {
    groq(&checked.body, &OPTIONS)
        .map(|reply| reply.reply.response)
        .map_err(|error| params::provider_error(error.status_code(), error.to_string()))
}

fn fill_extras(raw: &Json, reply: &mut ChatResponse) -> Result<(), OperationError> {
    let Some(fields) = raw.as_object() else {
        return Ok(());
    };
    for (name, value) in fields {
        if RESPONSE_KEYS.contains(&name.as_str()) {
            continue;
        }
        let encoded =
            serde_json::to_value(value).map_err(|source| OperationError::Encode { source })?;
        reply.extra.insert(name.clone(), encoded);
    }
    Ok(())
}

// Usage(**usage): the named parameters keep their own handling, and every other key is set through kwargs.
fn fill_usage(raw: &Json, usage: &mut ChatUsage) -> Result<(), OperationError> {
    let Some(fields) = raw.as_object() else {
        return Ok(());
    };
    let Some(Json::Object(usage_fields)) = fields.get("usage") else {
        return Ok(());
    };
    reasoning_tokens(usage_fields, usage);
    cached_tokens(usage_fields, usage);
    for (name, value) in usage_fields {
        if USAGE_KEYS.contains(&name.as_str()) {
            continue;
        }
        // cost and server_tool_use delete themselves when the provider sends null
        if matches!(name.as_str(), "server_tool_use" | "cost") && value == &Json::Null {
            continue;
        }
        let encoded =
            serde_json::to_value(value).map_err(|source| OperationError::Encode { source })?;
        usage.passthrough.insert(name.clone(), encoded);
    }
    Ok(())
}

// The truthy top-level reasoning_tokens fills the details the provider left unset, and text_tokens follows.
fn reasoning_tokens(fields: &Object, usage: &mut ChatUsage) {
    let Some(tokens) = count(fields, "reasoning_tokens").filter(|tokens| *tokens != 0) else {
        return;
    };
    let details = usage
        .completion_tokens_details
        .get_or_insert_with(BTreeMap::new);
    if details.get("reasoning_tokens").is_none_or(Option::is_none) {
        details.insert(String::from("reasoning_tokens"), Some(tokens));
    }
    if details.get("text_tokens").is_some_and(Option::is_some) {
        return;
    }
    let Some(completion) = count(fields, "completion_tokens") else {
        return;
    };
    let mut text = completion.saturating_sub(tokens);
    for name in ["image_tokens", "audio_tokens"] {
        if let Some(amount) = details.get(name).copied().flatten() {
            text = text.saturating_sub(amount);
        }
    }
    details.insert(String::from("text_tokens"), Some(text));
}

// DEEPSEEK and ANTHROPIC token counts fill cached_tokens, cache_read last, and cache_creation cache_write_tokens.
fn cached_tokens(fields: &Object, usage: &mut ChatUsage) {
    let cached = count(fields, "cache_read_input_tokens")
        .or_else(|| count(fields, "prompt_cache_hit_tokens"));
    if let Some(amount) = cached {
        usage
            .prompt_tokens_details
            .get_or_insert_with(BTreeMap::new)
            .insert(String::from("cached_tokens"), Some(amount));
    }
    if let Some(written) = count(fields, "cache_creation_input_tokens") {
        usage
            .prompt_tokens_details
            .get_or_insert_with(BTreeMap::new)
            .insert(String::from("cache_write_tokens"), Some(written));
    }
}

fn count(fields: &Object, name: &str) -> Option<u64> {
    match fields.get(name) {
        Some(Json::Number(number)) => number.as_u64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
