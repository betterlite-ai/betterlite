use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_mcp_selection::tools::{
    McpToolConfig, proxy_path_names, routes_through_gateway, should_use_mcp_gateway,
};
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::metadata::{FilterMetadata, emit_filter_metadata_safe};
use super::tools::{
    is_mcp_reference, is_native_function_tool, mcp_config, narrow, tool_name, tools_array,
};
use super::{ContextWindowError, SemanticFilterError, SemanticToolFilterHook};

impl SemanticToolFilterHook {
    pub async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: CallType,
    ) -> Result<(), ContextWindowError> {
        if !matches!(
            call_type,
            CallType::Completion | CallType::Acompletion | CallType::Aresponses
        ) {
            tracing::debug!(?call_type, "Skipping semantic filter for call type");
            return Ok(());
        }
        let Some(request_tools) = tools_array(data) else {
            tracing::debug!("No tools in request, skipping semantic filter");
            return Ok(());
        };
        let tools = request_tools.to_vec();
        let configs: Vec<McpToolConfig> = tools.iter().map(mcp_config).collect();
        if should_use_mcp_gateway(&configs) {
            expand_branch(self, user_api_key_dict, data, &tools, &configs).await
        } else {
            plain_branch(self, data, &tools).await
        }
    }
}

async fn expand_branch(
    hook: &SemanticToolFilterHook,
    user_api_key_dict: &UserAPIKeyAuth,
    data: &mut JsonMap,
    tools: &[JsonValue],
    configs: &[McpToolConfig],
) -> Result<(), ContextWindowError> {
    tracing::debug!("Detected litellm_proxy MCP references, expanding before semantic filtering");
    if !hook.settings.enabled {
        tracing::debug!("Semantic filter disabled, leaving MCP references untouched");
        return Ok(());
    }
    match run_expansion(hook, user_api_key_dict, data, tools, configs).await {
        Ok(()) => Ok(()),
        Err(SemanticFilterError::ContextWindow(message)) => Err(ContextWindowError { message }),
        Err(error) => {
            tracing::error!("Failed to expand MCP references: {error}");
            Ok(())
        }
    }
}

async fn run_expansion(
    hook: &SemanticToolFilterHook,
    user_api_key_dict: &UserAPIKeyAuth,
    data: &mut JsonMap,
    tools: &[JsonValue],
    configs: &[McpToolConfig],
) -> Result<(), SemanticFilterError> {
    let native_count = tools.iter().filter(|tool| !is_mcp_reference(tool)).count();
    let expanded = hook
        .runtime
        .expand_mcp_tools(tools, user_api_key_dict)
        .await?;
    if expanded.is_empty() {
        tracing::warn!("No tools expanded from MCP references");
        return Ok(());
    }
    let filtered_names = filter_expanded(hook, data, &expanded).await?;
    let narrowed = narrow_references(hook, tools, configs, &filtered_names).await;
    let total_after = narrowed.len();
    data.insert("tools".to_owned(), JsonValue::Array(narrowed));
    let metadata = FilterMetadata {
        mcp_count: expanded.len(),
        filtered_names: &filtered_names,
        native_count,
        total_after,
    };
    emit_filter_metadata_safe(data, &metadata);
    tracing::info!(
        "Expanded MCP references to {} tools ({} native preserved), semantic filter selected {}",
        expanded.len(),
        native_count,
        filtered_names.len()
    );
    Ok(())
}

async fn narrow_references(
    hook: &SemanticToolFilterHook,
    tools: &[JsonValue],
    configs: &[McpToolConfig],
    filtered_names: &[String],
) -> Vec<JsonValue> {
    let selected_names: Vec<String> = filtered_names
        .iter()
        .filter(|name| !name.is_empty())
        .cloned()
        .collect();
    let served = hook
        .runtime
        .served_mcp_names(proxy_path_names(configs))
        .await;
    let routes = routes_through_gateway(configs, &served);
    narrow(tools, &routes, &selected_names)
}

async fn filter_expanded(
    hook: &SemanticToolFilterHook,
    data: &JsonMap,
    expanded: &[JsonValue],
) -> Result<Vec<String>, SemanticFilterError> {
    let messages = query_messages(data);
    let query = hook.index.extract_user_query(&messages);
    if query.is_empty() {
        tracing::debug!("No user query found, skipping semantic filter on expanded MCP tools");
        return Ok(expanded.iter().map(tool_name).map(str::to_owned).collect());
    }
    hook.index.filter_tool_names(&query, expanded).await
}

async fn plain_branch(
    hook: &SemanticToolFilterHook,
    data: &mut JsonMap,
    tools: &[JsonValue],
) -> Result<(), ContextWindowError> {
    let Some(messages) = request_messages(data) else {
        tracing::debug!("No messages in request, skipping semantic filter");
        return Ok(());
    };
    if !hook.settings.enabled {
        tracing::debug!("Semantic filter disabled, skipping");
        return Ok(());
    }
    match run_plain(hook, data, tools, &messages).await {
        Ok(()) => Ok(()),
        Err(SemanticFilterError::ContextWindow(message)) => Err(ContextWindowError { message }),
        Err(error) => {
            tracing::warn!("Semantic tool filter hook failed: {error}. Proceeding with all tools.");
            Ok(())
        }
    }
}

async fn run_plain(
    hook: &SemanticToolFilterHook,
    data: &mut JsonMap,
    tools: &[JsonValue],
    messages: &[JsonValue],
) -> Result<(), SemanticFilterError> {
    let query = hook.index.extract_user_query(messages);
    if query.is_empty() {
        tracing::debug!("No user query found, skipping semantic filter");
        return Ok(());
    }
    let (mcp_tools, mcp_indices, native_count) = partition_tools(hook, tools).await;
    tracing::debug!(
        mcp = mcp_tools.len(),
        native = native_count,
        "Applying semantic filter to request tools"
    );
    let filtered_names = if mcp_tools.is_empty() {
        Vec::new()
    } else {
        hook.index.filter_tool_names(&query, &mcp_tools).await?
    };
    let kept: BTreeSet<&str> = filtered_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    let filtered_tools = rebuild_tools(tools, &mcp_indices, &kept);
    let total_after = filtered_tools.len();
    data.insert("tools".to_owned(), JsonValue::Array(filtered_tools));
    let metadata = FilterMetadata {
        mcp_count: mcp_tools.len(),
        filtered_names: &filtered_names,
        native_count,
        total_after,
    };
    emit_filter_metadata_safe(data, &metadata);
    Ok(())
}

fn rebuild_tools(
    tools: &[JsonValue],
    mcp_indices: &BTreeSet<usize>,
    kept: &BTreeSet<&str>,
) -> Vec<JsonValue> {
    let mut filtered_tools = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let is_mcp = mcp_indices.contains(&index);
        if !is_mcp || kept.contains(tool_name(tool)) {
            filtered_tools.push(tool.clone());
        }
    }
    filtered_tools
}

async fn partition_tools(
    hook: &SemanticToolFilterHook,
    tools: &[JsonValue],
) -> (Vec<JsonValue>, BTreeSet<usize>, usize) {
    let mut mcp_tools = Vec::new();
    let mut mcp_indices = BTreeSet::new();
    let mut native_count = 0_usize;
    for (index, tool) in tools.iter().enumerate() {
        if is_mcp_tool(hook, tool).await {
            mcp_indices.insert(index);
            mcp_tools.push(tool.clone());
        } else {
            native_count = native_count.saturating_add(1_usize);
        }
    }
    (mcp_tools, mcp_indices, native_count)
}

async fn is_mcp_tool(hook: &SemanticToolFilterHook, tool: &JsonValue) -> bool {
    if is_native_function_tool(tool) {
        return false;
    }
    let name = tool_name(tool);
    if name.is_empty() {
        return false;
    }
    hook.index.indexes_tool(name).await
}

fn query_messages(data: &JsonMap) -> Vec<JsonValue> {
    let source = match data.get("messages") {
        Some(JsonValue::Null) | None => data.get("input"),
        Some(value) => Some(value),
    };
    let Some(raw) = source else {
        return Vec::new();
    };
    if let Some(text) = raw.as_str() {
        return vec![user_message(text)];
    }
    raw.as_array().cloned().unwrap_or_default()
}

fn user_message(text: &str) -> JsonValue {
    let mut message = JsonMap::new();
    message.insert("role".to_owned(), JsonValue::String("user".to_owned()));
    message.insert("content".to_owned(), JsonValue::String(text.to_owned()));
    JsonValue::Object(message)
}

fn request_messages(data: &JsonMap) -> Option<Vec<JsonValue>> {
    let raw = match data.get("messages") {
        Some(JsonValue::Null) | None => data.get("input"),
        Some(value) => Some(value),
    };
    let JsonValue::Array(messages) = raw? else {
        return None;
    };
    if messages.is_empty() {
        return None;
    }
    Some(messages.clone())
}
