use betterlite_models::decisions::Json;
use serde::de::DeserializeOwned;

use self::schema::{
    AdditionalTools, ApplyCall, ApplyOut, CodeCall, CompactionItem, ComputerCall, ComputerOutput,
    CustomCall, CustomOut, EasyMsg, FileSearch, FnCall, FnOutput, ImageCall, ItemRef, LocalOut,
    LocalShell, McpCallItem, McpList, McpRequest, McpResponse, Object, OutputMsg, ProgramItem,
    ProgramOutputItem, ReasoningItem, ShellCallItem, ShellOutputItem, ToolSearchCall,
    ToolSearchOutput, WebSearch,
};
use crate::compaction_history::error::RequestValidationError;

pub mod schema;

type Verdict = Result<(), RequestValidationError>;

fn parse<T: DeserializeOwned>(position: usize, kind: &'static str, item: &Json) -> Verdict {
    let parsed = serde_json::to_value(item).and_then(serde_json::from_value::<T>);
    match parsed {
        Ok(_) => Ok(()),
        Err(source) => Err(RequestValidationError::Invalid {
            position,
            kind,
            source,
        }),
    }
}

fn validate_message(position: usize, item: &Json) -> Verdict {
    parse::<EasyMsg>(position, "message", item)
        .or_else(|_| parse::<OutputMsg>(position, "message", item))
}

fn validate_untyped(position: usize, item: &Json) -> Verdict {
    let message = parse::<EasyMsg>(position, "message", item);
    if message.is_ok() {
        return Ok(());
    }
    let reference = parse::<ItemRef>(position, "item_reference", item);
    if reference.is_ok() {
        return Ok(());
    }
    message
}

fn validate_kind(position: usize, kind: &str, item: &Json) -> Verdict {
    match kind {
        "message" => validate_message(position, item),
        "function_call" => parse::<FnCall>(position, "function_call", item),
        "custom_tool_call" => parse::<CustomCall>(position, "custom_tool_call", item),
        "function_call_output" => parse::<FnOutput>(position, "function_call_output", item),
        "custom_tool_call_output" => parse::<CustomOut>(position, "custom_tool_call_output", item),
        "computer_call" => parse::<ComputerCall>(position, "computer_call", item),
        "computer_call_output" => parse::<ComputerOutput>(position, "computer_call_output", item),
        "file_search_call" => parse::<FileSearch>(position, "file_search_call", item),
        "web_search_call" => parse::<WebSearch>(position, "web_search_call", item),
        "tool_search_call" => parse::<ToolSearchCall>(position, "tool_search_call", item),
        "tool_search_output" => parse::<ToolSearchOutput>(position, "tool_search_output", item),
        "additional_tools" => parse::<AdditionalTools>(position, "additional_tools", item),
        "reasoning" => parse::<ReasoningItem>(position, "reasoning", item),
        "compaction" => parse::<CompactionItem>(position, "compaction", item),
        "image_generation_call" => parse::<ImageCall>(position, "image_generation_call", item),
        "code_interpreter_call" => parse::<CodeCall>(position, "code_interpreter_call", item),
        "local_shell_call" => parse::<LocalShell>(position, "local_shell_call", item),
        "local_shell_call_output" => parse::<LocalOut>(position, "local_shell_call_output", item),
        "shell_call" => parse::<ShellCallItem>(position, "shell_call", item),
        "shell_call_output" => parse::<ShellOutputItem>(position, "shell_call_output", item),
        "apply_patch_call" => parse::<ApplyCall>(position, "apply_patch_call", item),
        "apply_patch_call_output" => parse::<ApplyOut>(position, "apply_patch_call_output", item),
        "mcp_list_tools" => parse::<McpList>(position, "mcp_list_tools", item),
        "mcp_approval_request" => parse::<McpRequest>(position, "mcp_approval_request", item),
        "mcp_approval_response" => parse::<McpResponse>(position, "mcp_approval_response", item),
        "mcp_call" => parse::<McpCallItem>(position, "mcp_call", item),
        "compaction_trigger" => parse::<Object>(position, "compaction_trigger", item),
        "item_reference" => parse::<ItemRef>(position, "item_reference", item),
        "program" => parse::<ProgramItem>(position, "program", item),
        "program_output" => parse::<ProgramOutputItem>(position, "program_output", item),
        _ => Err(RequestValidationError::UnknownType {
            position,
            kind: kind.to_owned(),
        }),
    }
}

fn validate_item(position: usize, item: &Json) -> Verdict {
    let Json::Object(fields) = item else {
        return Ok(());
    };
    match fields.get("type") {
        None => validate_untyped(position, item),
        Some(Json::Null) => parse::<ItemRef>(position, "item_reference", item),
        Some(Json::Text(kind)) => validate_kind(position, kind.as_str(), item),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(RequestValidationError::TypeNotText { position })
        }
    }
}

pub(crate) fn validate_input_items(items: &[Json]) -> Verdict {
    for (position, item) in items.iter().enumerate() {
        validate_item(position, item)?;
    }
    Ok(())
}
