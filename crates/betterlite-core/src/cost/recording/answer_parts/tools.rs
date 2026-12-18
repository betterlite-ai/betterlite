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

use super::{AnswerPartsError, field_as, object};
use crate::cost::completion::usage::pricing::pricing_usage;
use crate::cost::recording::CostRequest;
use crate::cost::recording::identity::object_value;
use crate::cost::usage::{BillingResponse, BillingUsage, ResponseKind, get_usage_object};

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

pub(super) fn usage(
    kind: ResponseKind,
    fields: &IndexMap<String, Json>,
) -> Result<ToolUsage, AnswerPartsError> {
    let response = BillingResponse {
        kind,
        usage: BillingUsage::Mapping(fields),
        service_tier: None,
        hidden_params: None,
    };
    let mut logged =
        get_usage_object(&response)?.ok_or(AnswerPartsError::Field { field: "usage" })?;
    let cost = CostUsage::from(&pricing_usage(&logged)?);
    // Responses keeps server_tool_use in extras, while chat has a dedicated field.
    if let Some(server) = logged.server_tool_use {
        logged
            .extras
            .insert("server_tool_use".to_owned(), Json::Object(server));
    }
    Ok(ToolUsage {
        cost,
        server_tool_use: field_as(&logged.extras, "server_tool_use")?,
        server_side_details: object(&logged.extras, "server_side_tool_usage_details")?.cloned(),
    })
}

pub(super) fn response(
    kind: ResponseKind,
    fields: &IndexMap<String, Json>,
) -> Result<ToolBillingResponse, AnswerPartsError> {
    let usage = object(fields, "usage")?
        .map(|record| usage(kind, record))
        .transpose()?;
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
