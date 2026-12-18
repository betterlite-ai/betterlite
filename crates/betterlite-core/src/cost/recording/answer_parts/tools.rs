use betterlite_models::cost_usage::CostUsage;
use betterlite_models::cost_usage::tool_projection::ToolUsage;
use betterlite_models::decisions::Json;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_fees::scalar::VectorStoreUsage;
use betterlite_models::tool_signals::conversions::{extract_token_counts, safe_convert_to_int};
use betterlite_models::tool_signals::kwargs::{FileSearchTool, WebSearchOptions};
use betterlite_models::tool_signals::response::{
    ChatView, OutputItem, ResponsesView, ToolBillingResponse,
};
use indexmap::IndexMap;
use std::collections::BTreeMap;

use super::{AnswerPartsError, field_as, object};
use crate::cost::recording::CostRequest;
use crate::cost::recording::identity::object_value;
use crate::cost::usage::ResponseKind;

pub(super) fn parameters(request: &CostRequest<'_>) -> Result<BuiltInToolParams, AnswerPartsError> {
    let params = request.standard_built_in_tools_params;
    let mut tools = BuiltInToolParams::default();
    if let Some(fields) = object(params, "web_search_options")? {
        tools.web_search_options = Some(WebSearchOptions {
            fields: fields.clone(),
        });
    }
    if let Some(fields) = object(params, "file_search")? {
        tools.file_search = Some(FileSearchTool {
            fields: fields.clone(),
        });
    }
    if let Some(storage) = object(params, "vector_store_usage")? {
        tools.vector_store_usage = Some(VectorStoreUsage {
            storage_gb: field_as(storage, "storage_gb")?,
            days: field_as(storage, "days")?,
        });
    }
    if object(params, "computer_use_usage")?.is_some() {
        tools.computer_use_usage = Some(extract_token_counts(params.get("computer_use_usage"))?);
    }
    if let Some(value) = params.get("code_interpreter_sessions") {
        tools.code_interpreter_sessions = safe_convert_to_int(value)?;
    }
    Ok(tools)
}

pub(super) fn usage(fields: &IndexMap<String, Json>) -> Result<ToolUsage, AnswerPartsError> {
    let details = object(fields, "prompt_tokens_details")?;
    let cache_read_tokens = details
        .map(|record| field_as(record, "cached_tokens"))
        .transpose()?
        .flatten();
    Ok(ToolUsage {
        cost: CostUsage {
            prompt_tokens: field_as(fields, "prompt_tokens")?.unwrap_or_default(),
            completion_tokens: field_as(fields, "completion_tokens")?.unwrap_or_default(),
            total_tokens: field_as(fields, "total_tokens")?.unwrap_or_default(),
            prompt_details: field_as(fields, "prompt_tokens_details")?,
            completion_details: field_as(fields, "completion_tokens_details")?,
            cache_read_tokens,
            numeric_extras: BTreeMap::new(),
        },
        server_tool_use: field_as(fields, "server_tool_use")?,
        server_side_details: object(fields, "server_side_tool_usage_details")?.cloned(),
    })
}

pub(super) fn response(
    kind: ResponseKind,
    fields: &IndexMap<String, Json>,
) -> Result<ToolBillingResponse, AnswerPartsError> {
    let usage = object(fields, "usage")?.map(usage).transpose()?;
    if kind == ResponseKind::Chat {
        let choices = field_as(fields, "choices")?.unwrap_or_default();
        return Ok(ToolBillingResponse::Chat(ChatView { choices, usage }));
    }
    let mut output = Vec::new();
    if let Some(value) = fields
        .get("output")
        .filter(|item| !matches!(item, Json::Null))
    {
        let Json::List(items) = value else {
            return Err(AnswerPartsError::Field { field: "output" });
        };
        for item in items {
            let record = object_value(item).ok_or(AnswerPartsError::Field { field: "output" })?;
            let mut projected = IndexMap::new();
            if let Some(tag) = record.get("type") {
                projected.insert("type".to_owned(), tag.clone());
            }
            output.push(OutputItem::Mapping(projected));
        }
    }
    Ok(ToolBillingResponse::Responses(ResponsesView {
        output,
        tool_usage: fields.get("tool_usage").cloned(),
        usage,
    }))
}
