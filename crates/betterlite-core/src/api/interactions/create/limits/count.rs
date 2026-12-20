use super::super::request::{
    InteractionCreateInput, InteractionCreateRequest, InteractionEnvironment, InteractionInputItem,
    InteractionStep, InteractionStepContent,
};
use betterlite_interactions::types::content::{Content, ThoughtSummaryItem, ToolResultValue};
use betterlite_interactions::types::interaction::{Turn, TurnContent};
use betterlite_interactions::types::json::{Json as InteractionJson, Object as InteractionObject};
use betterlite_interactions::types::tools::Tool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;

fn interaction_object_members(fields: &InteractionObject) -> usize {
    fields.values().fold(fields.len(), |count, item| {
        count.saturating_add(interaction_json_members(item))
    })
}
fn interaction_json_members(value: &InteractionJson) -> usize {
    match value {
        InteractionJson::List(items) => items.iter().fold(items.len(), |count, item| {
            count.saturating_add(interaction_json_members(item))
        }),
        InteractionJson::Object(fields) => interaction_object_members(fields),
        InteractionJson::Null
        | InteractionJson::Bool(_)
        | InteractionJson::Number(_)
        | InteractionJson::Text(_) => 0_usize,
    }
}
fn json_members(value: &Json) -> usize {
    match value {
        Json::List(items) => items.iter().fold(items.len(), |count, item| {
            count.saturating_add(json_members(item))
        }),
        Json::Object(fields) => fields.values().fold(fields.len(), |count, item| {
            count.saturating_add(json_members(item))
        }),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => 0_usize,
    }
}
fn json_value_members(value: &JsonValue) -> usize {
    match value {
        JsonValue::Array(items) => items.iter().fold(items.len(), |count, item| {
            count.saturating_add(json_value_members(item))
        }),
        JsonValue::Object(fields) => fields.values().fold(fields.len(), |count, item| {
            count.saturating_add(json_value_members(item))
        }),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => 0_usize,
    }
}
fn tool_members(tool: &Tool) -> usize {
    match tool {
        Tool::Function(function) => function
            .parameters
            .as_ref()
            .map_or(0_usize, interaction_json_members),
        Tool::GoogleSearch | Tool::CodeExecution | Tool::UrlContext => 0_usize,
        Tool::ComputerUse(computer) => computer
            .excluded_predefined_functions
            .as_ref()
            .map_or(0_usize, Vec::len),
        Tool::McpServer(server) => {
            let mut count = 0_usize;
            if let Some(headers) = &server.headers {
                count = headers.len();
            }
            if let Some(allowed) = &server.allowed_tools {
                count = count.saturating_add(allowed.len());
                for entry in allowed {
                    if let Some(tools) = &entry.tools {
                        count = count.saturating_add(tools.len());
                    }
                }
            }
            count
        }
        Tool::FileSearch(search) => search
            .file_search_store_names
            .as_ref()
            .map_or(0_usize, Vec::len),
    }
}
fn content_result_members(result: &ToolResultValue) -> usize {
    match result {
        ToolResultValue::Text(_) => 0_usize,
        ToolResultValue::Object(fields) => interaction_object_members(fields),
    }
}
fn content_members(content: &Content) -> usize {
    match content {
        Content::Text(text) => text.annotations.as_ref().map_or(0_usize, Vec::len),
        Content::Image(_) | Content::Audio(_) | Content::Document(_) | Content::Video(_) => 0_usize,
        Content::Thought(thought) => match &thought.summary {
            Some(summary) => summary.iter().fold(summary.len(), |count, item| {
                let nested = match item {
                    ThoughtSummaryItem::Text(text) => {
                        text.annotations.as_ref().map_or(0_usize, Vec::len)
                    }
                    ThoughtSummaryItem::Image(_) => 0_usize,
                };
                count.saturating_add(nested)
            }),
            None => 0_usize,
        },
        Content::FunctionCall(call) => interaction_object_members(&call.arguments),
        Content::FunctionResult(found) => content_result_members(&found.result),
        Content::CodeExecutionCall(_) | Content::CodeExecutionResult(_) => 0_usize,
        Content::UrlContextCall(call) => match &call.arguments {
            Some(arguments) => arguments.urls.as_ref().map_or(0_usize, Vec::len),
            None => 0_usize,
        },
        Content::UrlContextResult(found) => found.result.as_ref().map_or(0_usize, Vec::len),
        Content::GoogleSearchCall(call) => match &call.arguments {
            Some(arguments) => arguments.queries.as_ref().map_or(0_usize, Vec::len),
            None => 0_usize,
        },
        Content::GoogleSearchResult(found) => found.result.as_ref().map_or(0_usize, Vec::len),
        Content::McpServerToolCall(call) => interaction_object_members(&call.arguments),
        Content::McpServerToolResult(found) => content_result_members(&found.result),
        Content::FileSearchResult(found) => found.result.as_ref().map_or(0_usize, Vec::len),
    }
}
fn step_members(step: &InteractionStep) -> usize {
    match &step.content {
        None | Some(InteractionStepContent::Text(_)) => 0_usize,
        Some(InteractionStepContent::Content(item)) => content_members(item),
        Some(InteractionStepContent::ContentList(items)) => {
            items.iter().fold(items.len(), |count, item| {
                count.saturating_add(content_members(item))
            })
        }
    }
}
fn turn_members(turn: &Turn) -> usize {
    match &turn.content {
        Some(TurnContent::Content(items)) => items.iter().fold(items.len(), |count, item| {
            count.saturating_add(content_members(item))
        }),
        Some(TurnContent::Text(_)) | None => 0_usize,
    }
}
fn input_members(input: &InteractionCreateInput) -> usize {
    match input {
        InteractionCreateInput::Text(_) => 1_usize,
        InteractionCreateInput::Content(item) => 1_usize.saturating_add(content_members(item)),
        InteractionCreateInput::Step(step) => 1_usize.saturating_add(step_members(step)),
        InteractionCreateInput::Turn(turn) => 1_usize.saturating_add(turn_members(turn)),
        InteractionCreateInput::List(items) => items.iter().fold(items.len(), |count, item| {
            let nested = match item {
                InteractionInputItem::Content(content) => content_members(content),
                InteractionInputItem::Step(step) => step_members(step),
                InteractionInputItem::Turn(turn) => turn_members(turn),
            };
            count.saturating_add(nested)
        }),
    }
}
pub(super) fn item_count(request: &InteractionCreateRequest<'_>) -> usize {
    let mut count = request
        .kwargs
        .values()
        .fold(request.kwargs.len(), |total, value| {
            total.saturating_add(json_members(value))
        });
    count = count.saturating_add(request.extra_headers.len());
    if let Some(body) = request.extra_body {
        count = body
            .values()
            .fold(count.saturating_add(body.len()), |total, value| {
                total.saturating_add(json_value_members(value))
            });
    }
    if let Some(tools) = request.tools {
        count = tools
            .iter()
            .fold(count.saturating_add(tools.len()), |total, tool| {
                total.saturating_add(tool_members(tool))
            });
    }
    if let Some(modalities) = request.response_modalities {
        count = count.saturating_add(modalities.len());
    }
    if let Some(format) = request.response_format {
        count = count.saturating_add(interaction_object_members(format));
    }
    if let Some(input) = request.input {
        count = count.saturating_add(input_members(input));
    }
    if let Some(InteractionEnvironment::Config(object)) = request.environment {
        count = count.saturating_add(interaction_object_members(object));
    }
    if let Some(config) = request.generation_config {
        count = count.saturating_add(interaction_object_members(config));
    }
    count
}
