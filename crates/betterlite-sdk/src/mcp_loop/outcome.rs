use std::collections::BTreeMap;

use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{ChatMcpLoopResult, Completion};
use betterlite_core::api::chat_mcp_plans::metadata::McpMetadata;
use betterlite_core::api::chat_mcp_plans::records::ChatMcpPlansResult;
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

// The follow-up transport and the outer runner both read a target reply back into the loop's records.
pub(crate) fn convert_outcome<E>(outcome: CallOutcome) -> Result<ChatMcpLoopResult<'static>, E>
where
    E: From<serde_json::Error>,
{
    match outcome {
        CallOutcome::Response(json) => {
            let encoded = serde_json::to_value(&json)?;
            match serde_json::from_value::<Completion>(encoded).ok() {
                Some(response) => Ok(ChatMcpLoopResult::Completion(Box::new(response))),
                None => Ok(ChatMcpLoopResult::Other(serde_json::from_value(
                    serde_json::to_value(&json)?,
                )?)),
            }
        }
        CallOutcome::ChatStream(stream) => match stream.model_response {
            Json::List(chunks) => Ok(ChatMcpLoopResult::Stream(chunks_stream(chunks)?)),
            value @ (Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::Object(_)) => Ok(ChatMcpLoopResult::Other(serde_json::from_value(
                serde_json::to_value(&value)?,
            )?)),
        },
        CallOutcome::ResponsesStream(json) => Ok(ChatMcpLoopResult::Other(serde_json::from_value(
            serde_json::to_value(&json)?,
        )?)),
    }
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

pub(crate) async fn outcome_of_loop(
    result: ChatMcpLoopResult<'_>,
) -> Result<CallOutcome, CompletionCallError> {
    match result {
        ChatMcpLoopResult::Completion(response) => Ok(CallOutcome::Response(
            serde_json::from_value(serde_json::to_value(&response)?)?,
        )),
        ChatMcpLoopResult::Other(value) => Ok(CallOutcome::Response(serde_json::from_value(
            serde_json::to_value(&value)?,
        )?)),
        ChatMcpLoopResult::Stream(stream) => collect_chunks(stream).await,
    }
}

async fn collect_chunks(
    mut stream: BoxStream<'_, Result<StreamChunk, ChatMcpError>>,
) -> Result<CallOutcome, CompletionCallError> {
    let mut chunks = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|error| CompletionCallError::McpLoop(Box::new(error)))?;
        chunks.push(serde_json::from_value(serde_json::to_value(chunk)?)?);
    }
    Ok(CallOutcome::ChatStream(ChatStream {
        model_response: Json::List(chunks),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: IndexMap::new(),
    }))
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

pub(crate) fn as_text(json: &Json) -> Option<&str> {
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
            attach_to_final_chunk(&mut stream.model_response, &added);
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
        let Json::Object(choice_fields) = choice else {
            continue;
        };
        let Some(Json::Object(message)) = choice_fields.get_mut("message") else {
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
        let Json::Object(chunk_fields) = chunk else {
            continue;
        };
        let Some(Json::List(choices)) = chunk_fields.get_mut("choices") else {
            continue;
        };
        if choices.is_empty() {
            continue;
        }
        for choice in choices.iter_mut() {
            let Json::Object(choice_fields) = choice else {
                continue;
            };
            let Some(Json::Object(delta)) = choice_fields.get_mut("delta") else {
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
