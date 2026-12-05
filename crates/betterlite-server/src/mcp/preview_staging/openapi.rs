use std::collections::BTreeSet;
use std::future::Future;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::Resolve;
use betterlite_mcp::openapi_tools::document::{OpenApiDocument, Operation};
use betterlite_mcp::openapi_tools::error::OpenApiError;
use betterlite_mcp::openapi_tools::input_schema::build_input_schema;
use betterlite_mcp::openapi_tools::naming::{TOOL_NAME_MAX_LEN, sanitize_openapi_tool_name};
use betterlite_mcp::openapi_tools::parameters::resolve_operation_params;
use betterlite_mcp::openapi_tools::spec_loading::load_openapi_spec_async;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Object;
use serde::Serialize;

mod tests;

#[derive(Debug, Serialize)]
pub struct ToolsResponse {
    pub tools: Vec<McpTool>,
    pub error: Option<bool>,
    pub message: String,
}

pub trait SpecLoader: Send + Sync + 'static {
    fn load(
        &self,
        location: &str,
    ) -> impl Future<Output = Result<OpenApiDocument, OpenApiError>> + Send;
}

pub struct OpenApiLoader<Resolver> {
    pub fetcher: UserUrlFetcher<Resolver>,
    pub client: ProxiedClient,
}

impl<Resolver> SpecLoader for OpenApiLoader<Resolver>
where
    Resolver: Resolve + 'static,
{
    async fn load(&self, location: &str) -> Result<OpenApiDocument, OpenApiError> {
        load_openapi_spec_async(&self.fetcher, &self.client, location, None).await
    }
}

pub async fn preview_openapi_tools<Loader>(spec_path: &str, loader: &Loader) -> ToolsResponse
where
    Loader: SpecLoader,
{
    match loader.load(spec_path).await {
        Ok(document) => {
            let tools = document_tools(&document);
            let message = format!("Found {} tools from OpenAPI spec", tools.len());
            ToolsResponse {
                tools,
                error: None,
                message,
            }
        }
        Err(error) => {
            tracing::error!("Error previewing OpenAPI tools: {error}");
            ToolsResponse {
                tools: Vec::new(),
                error: Some(true),
                message: format!("Failed to load OpenAPI spec: {error}"),
            }
        }
    }
}

fn document_tools(document: &OpenApiDocument) -> Vec<McpTool> {
    let mut used = BTreeSet::new();
    let mut tools = Vec::new();
    for (path, item) in &document.paths {
        for method in ["get", "post", "put", "delete", "patch"] {
            let Some(operation) = item.operations.get(method) else {
                continue;
            };
            let raw = operation
                .operation_id
                .clone()
                .unwrap_or_else(|| format!("{method}_{path}"));
            let name = unique_name(&raw, &mut used);
            let resolved = resolve_operation_params(operation, item, &document.components);
            tools.push(McpTool {
                name,
                description: Some(description(operation, method, path)),
                input_schema: Some(build_input_schema(&resolved)),
                extra: Object::new(),
            });
        }
    }
    tools
}

fn unique_name(raw: &str, used: &mut BTreeSet<String>) -> String {
    let base = sanitize_openapi_tool_name(raw);
    let mut candidate = base.clone();
    for number in 2_usize.. {
        if used.insert(candidate.clone()) {
            return candidate;
        }
        let suffix = format!("_{number}");
        let prefix: String = base
            .chars()
            .take(TOOL_NAME_MAX_LEN.saturating_sub(suffix.len()))
            .collect();
        candidate = format!("{prefix}{suffix}");
    }
    candidate
}

fn description(operation: &Operation, method: &str, path: &str) -> String {
    operation
        .description
        .as_deref()
        .filter(|text| !text.is_empty())
        .or_else(|| operation.summary.as_deref().filter(|text| !text.is_empty()))
        .map_or_else(
            || format!("{} {path}", method.to_uppercase()),
            str::to_owned,
        )
}
