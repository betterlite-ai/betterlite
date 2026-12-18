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

pub(super) fn parameters(
    params: &IndexMap<String, Json>,
) -> Result<BuiltInToolParams, AnswerPartsError> {
    let vector_store_usage = if let Some(storage) = object(params, "vector_store_usage")? {
        Some(VectorStoreUsage {
            storage_gb: field_as(storage, "storage_gb")?,
            days: field_as(storage, "days")?,
        })
    } else {
        None
    };
    let computer_use_usage = object(params, "computer_use_usage")?
        .map(|_| extract_token_counts(params.get("computer_use_usage")))
        .transpose()?;
    Ok(BuiltInToolParams {
        web_search_options: object(params, "web_search_options")?
            .cloned()
            .map(|fields| WebSearchOptions { fields }),
        file_search: object(params, "file_search")?
            .cloned()
            .map(|fields| FileSearchTool { fields }),
        vector_store_usage,
        computer_use_usage,
        code_interpreter_sessions: params
            .get("code_interpreter_sessions")
            .map(safe_convert_to_int)
            .transpose()?
            .flatten(),
    })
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

pub(super) fn chat(
    fields: &IndexMap<String, Json>,
) -> Result<ToolBillingResponse, AnswerPartsError> {
    let choices = field_as(fields, "choices")?.unwrap_or_default();
    Ok(ToolBillingResponse::Chat(ChatView {
        choices,
        usage: object(fields, "usage")?.map(usage).transpose()?,
    }))
}

pub(super) fn responses(
    fields: &IndexMap<String, Json>,
) -> Result<ToolBillingResponse, AnswerPartsError> {
    let output = match fields.get("output") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::List(items)) => items
            .iter()
            .map(|item| {
                let Json::Object(record) = item else {
                    return Err(AnswerPartsError::Field { field: "output" });
                };
                let mut projected = IndexMap::new();
                if let Some(kind) = record.get("type") {
                    projected.insert("type".to_owned(), kind.clone());
                }
                Ok(OutputItem::Mapping(projected))
            })
            .collect::<Result<_, _>>()?,
        Some(Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::Object(_)) => {
            return Err(AnswerPartsError::Field { field: "output" });
        }
    };
    Ok(ToolBillingResponse::Responses(ResponsesView {
        output,
        tool_usage: fields.get("tool_usage").cloned(),
        usage: object(fields, "usage")?.map(usage).transpose()?,
    }))
}
