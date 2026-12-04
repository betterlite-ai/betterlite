use std::collections::BTreeMap;

use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{ChatMcpLoopResult, Completion};
use betterlite_core::api::chat_mcp_plans::metadata::McpMetadata;
use betterlite_core::api::chat_mcp_plans::records::{ChatMcpPlansResult, InitialReply};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_execute::records::CallContext as ExecuteCallContext;
use betterlite_mcp::tools::schemas::OpenAiTool;
use betterlite_models::decisions::Json;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use indexmap::IndexMap;

use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::completion_call::error::CompletionCallError;

pub(crate) fn reply_of(initial: &ChatMcpLoopResult<'_>) -> InitialReply {
    match initial {
        ChatMcpLoopResult::Completion(_) => InitialReply::Completion,
        ChatMcpLoopResult::Stream(_) => InitialReply::Stream,
        ChatMcpLoopResult::Other(_) => InitialReply::Other,
    }
}

pub(crate) fn loop_result_of(
    outcome: CallOutcome,
) -> Result<ChatMcpLoopResult<'static>, CompletionCallError> {
    match outcome {
        CallOutcome::Response(json) => match completion_of(&json) {
            Some(response) => Ok(ChatMcpLoopResult::Completion(Box::new(response))),
            None => other_result(json).map_err(CompletionCallError::from),
        },
        CallOutcome::ChatStream(stream) => match stream.model_response {
            Json::List(chunks) => chunks_stream(chunks)
                .map(ChatMcpLoopResult::Stream)
                .map_err(CompletionCallError::from),
            value => other_result(value).map_err(CompletionCallError::from),
        },
        CallOutcome::ResponsesStream(json) => other_result(json).map_err(CompletionCallError::from),
    }
}

pub(crate) fn follow_up_result(
    outcome: CallOutcome,
) -> Result<ChatMcpLoopResult<'static>, ChatMcpError> {
    match outcome {
        CallOutcome::Response(json) => match completion_of(&json) {
            Some(response) => Ok(ChatMcpLoopResult::Completion(Box::new(response))),
            None => other_result(json).map_err(ChatMcpError::from),
        },
        CallOutcome::ChatStream(stream) => match stream.model_response {
            Json::List(chunks) => Ok(ChatMcpLoopResult::Stream(chunks_stream(chunks)?)),
            value => other_result(value).map_err(ChatMcpError::from),
        },
        CallOutcome::ResponsesStream(json) => other_result(json).map_err(ChatMcpError::from),
    }
}

pub(crate) fn completion_of(json: &Json) -> Option<Completion> {
    let encoded = serde_json::to_value(json).ok()?;
    serde_json::from_value(encoded).ok()
}

fn other_result(json: Json) -> Result<ChatMcpLoopResult<'static>, serde_json::Error> {
    let encoded = serde_json::to_value(json)?;
    Ok(ChatMcpLoopResult::Other(serde_json::from_value(encoded)?))
}

fn chunks_stream(
    chunks: Vec<Json>,
) -> Result<BoxStream<'static, Result<StreamChunk, ChatMcpError>>, serde_json::Error> {
    let mut decoded = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        decoded.push(serde_json::from_value::<StreamChunk>(
            serde_json::to_value(chunk)?,
        )?);
    }
    Ok(stream::iter(decoded.into_iter().map(Ok::<StreamChunk, ChatMcpError>)).boxed())
}

pub(crate) fn loop_error(error: &ChatMcpError) -> CompletionCallError {
    CompletionCallError::Conversion {
        message: error.to_string(),
    }
}

pub(crate) async fn outcome_of_loop(
    result: ChatMcpLoopResult<'_>,
) -> Result<CallOutcome, CompletionCallError> {
    match result {
        ChatMcpLoopResult::Completion(response) => Ok(CallOutcome::Response(
            serde_json::from_value(serde_json::to_value(&response)?)?,
        )),
        ChatMcpLoopResult::Stream(mut stream) => {
            let mut chunks = Vec::new();
            while let Some(item) = stream.next().await {
                let chunk = item.map_err(|error| loop_error(&error))?;
                chunks.push(serde_json::from_value(serde_json::to_value(chunk)?)?);
            }
            Ok(CallOutcome::ChatStream(ChatStream {
                model_response: Json::List(chunks),
                json_mode: false,
                converted_from_mock: false,
            }))
        }
        ChatMcpLoopResult::Other(value) => Ok(CallOutcome::Response(serde_json::from_value(
            serde_json::to_value(value)?,
        )?)),
    }
}

pub(crate) fn execute_context(plan: &ChatMcpPlansResult<Json>) -> ExecuteCallContext {
    let discovery = plan.discovery.as_ref();
    let trace_id = discovery.and_then(|found| found.context.litellm_trace_id.clone());
    let tags = discovery
        .map(|found| {
            found
                .context
                .request_tags
                .iter()
                .filter_map(|tag| as_text(tag).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    ExecuteCallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: Some(plan.call_state.id.to_string()),
        trace_id,
        tags,
        guardrail_context: BTreeMap::new(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    }
}

fn as_text(json: &Json) -> Option<&str> {
    match json {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

// ChatMcpPlansResult::after_initial for the metadata branch: LiteLLM's _add_mcp_metadata_to_response.
pub(crate) fn attach_metadata(
    outcome: &mut CallOutcome,
    tools: &[OpenAiTool],
) -> Result<(), CompletionCallError> {
    if tools.is_empty() {
        return Ok(());
    }
    let metadata = McpMetadata {
        mcp_list_tools: Some(tools.to_vec()),
        mcp_tool_calls: None,
        mcp_call_results: None,
    };
    let added: Json = serde_json::from_value(serde_json::to_value(&metadata)?)?;
    match outcome {
        CallOutcome::Response(json) => attach_to_messages(json, &added),
        CallOutcome::ChatStream(stream) => {
            attach_to_final_chunk(&mut stream.model_response, &added)
        }
        CallOutcome::ResponsesStream(_) => {}
    }
    Ok(())
}

fn attach_to_messages(json: &mut Json, added: &Json) {
    let Json::Object(fields) = json else {
        return;
    };
    let Some(Json::List(choices)) = fields.get_mut("choices") else {
        return;
    };
    for choice in choices {
        let Json::Object(choice) = choice else {
            continue;
        };
        let Some(Json::Object(message)) = choice.get_mut("message") else {
            continue;
        };
        let slot = message
            .entry("provider_specific_fields".to_owned())
            .or_insert(Json::Object(IndexMap::new()));
        merge_metadata(slot, added);
    }
}

fn attach_to_final_chunk(response: &mut Json, added: &Json) {
    let Json::List(chunks) = response else {
        return;
    };
    for chunk in chunks.iter_mut().rev() {
        let Json::Object(chunk) = chunk else {
            continue;
        };
        let Some(Json::List(choices)) = chunk.get_mut("choices") else {
            continue;
        };
        if choices.is_empty() {
            continue;
        }
        for choice in choices.iter_mut() {
            let Json::Object(choice) = choice else {
                continue;
            };
            let Some(Json::Object(delta)) = choice.get_mut("delta") else {
                continue;
            };
            let slot = delta
                .entry("provider_specific_fields".to_owned())
                .or_insert(Json::Object(IndexMap::new()));
            merge_metadata(slot, added);
        }
        return;
    }
}

fn merge_metadata(slot: &mut Json, added: &Json) {
    let Json::Object(existing) = slot else {
        *slot = added.clone();
        return;
    };
    let Json::Object(extra) = added else {
        return;
    };
    for (name, value) in extra {
        existing.insert(name.clone(), value.clone());
    }
}
