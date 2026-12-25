use std::collections::BTreeMap;

use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_utils::prefixes::{
    iter_known_server_prefixes, match_known_server_prefix,
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio::time::timeout;

use crate::api::api_boundaries::{ApiBoundariesInput, ItemsBoundary};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::{McpToolCall, extract_tool_call_details};

use super::error::ExecuteError;
use super::logging::{LogRequest, ToolLog};
use super::metadata::{log_request, tool_metadata};
use super::records::{PreparedCall, ToolRequest};
use super::{
    ResponsesMcpExecute, ResponsesMcpExecuteInput, ResponsesMcpExecuteResult,
    decode_responses_mcp_execute, normalize_result,
};

impl ResponsesMcpExecute<'_> {
    pub async fn execute(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<ResponsesMcpExecuteResult, ExecuteError> {
        self.limits.check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: input.tool_calls.len(),
        }))?;
        let mut tool_results = Vec::new();
        for call in input.tool_calls {
            let details = extract_tool_call_details(call)?;
            if details.name.is_none() {
                tracing::warn!("Tool call missing name");
                continue;
            }
            let result = self.execute_text(input, call).await;
            tool_results.push(McpToolResult {
                tool_call_id: details.call_id,
                name: details.name,
                result,
            });
        }
        Ok(ResponsesMcpExecuteResult { tool_results })
    }

    async fn execute_text(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        call: &McpToolCall,
    ) -> String {
        let mut request_data = LogRequest {
            data: IndexMap::new(),
            start: None,
            route: "/responses/mcp/call_tool",
        };
        let executed = timeout(
            self.timeout,
            self.execute_one(input, call, &mut request_data),
        )
        .await;
        match executed {
            Ok(Ok(response)) => normalize_result(&response),
            Ok(Err(failure)) => self.failure(input, &request_data, &failure).await,
            Err(source) => {
                self.failure(input, &request_data, &ExecuteError::Timeout { source })
                    .await
            }
        }
    }

    async fn execute_one(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        call: &McpToolCall,
        log: &mut LogRequest,
    ) -> Result<CallToolResult, ExecuteError> {
        let prepared = self.prepare(input, call).await?;
        *log = log_request(input, &prepared, self.logging)?;
        let logger = self.initialize_log(log, &prepared).await?;
        self.dispatch(input, &prepared, log, logger.as_deref())
            .await
    }

    async fn dispatch(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        prepared: &PreparedCall,
        log: &LogRequest,
        logger: Option<&dyn ToolLog>,
    ) -> Result<CallToolResult, ExecuteError> {
        let request = ToolRequest {
            server_name: &prepared.server_name,
            name: &prepared.sanitized_name,
            arguments: &prepared.arguments,
            headers: input.headers,
            context: input.context,
            request_data: log,
            logger,
        };
        let mut result = self.port.call_tool(&request).await?;
        if input.context.proxy_logging {
            let data = logger.map_or_else(
                || {
                    IndexMap::from([(
                        "mcp_tool_name".to_owned(),
                        Json::Text(prepared.name.clone()),
                    )])
                },
                ToolLog::model_call_details,
            );
            result = self
                .port
                .post_mcp_call_hook(&data, input.context, result)
                .await?;
        }
        if let Some(active) = logger {
            result = self.log_success(active, result, prepared).await;
        }
        Ok(result)
    }

    async fn initialize_log(
        &self,
        log: &mut LogRequest,
        prepared: &PreparedCall,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        let logger = match self.logging.initialize(log).await {
            Ok(logger) => logger,
            Err(_failure) => {
                tracing::debug!("Failed to initialize logging for MCP tool call");
                None
            }
        };
        let encoded_args = serde_json::to_string(&prepared.arguments)
            .map_err(|source| ExecuteError::Metadata { source })?;
        log.data.insert(
            "arguments".to_owned(),
            serde_json::from_str(&encoded_args)
                .map_err(|source| ExecuteError::Metadata { source })?,
        );
        if let Some(active) = &logger
            && active.pre_call(log).await.is_err()
        {
            tracing::error!("Failed to run pre_call for MCP tool logging");
        }
        if let Some(active) = &logger {
            active.set_tool_metadata(tool_metadata(prepared)?);
        }
        Ok(logger)
    }

    async fn prepare(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        call: &McpToolCall,
    ) -> Result<PreparedCall, ExecuteError> {
        let details = extract_tool_call_details(call)?;
        let name = details.name.ok_or(ExecuteError::UnofferedTool)?;
        let arguments = self.arguments(details.arguments)?;
        let server_name = input
            .tool_server_map
            .get(&name)
            .ok_or(ExecuteError::UnofferedTool)?
            .clone();
        let mut server = self.port.get_mcp_server_by_name(&server_name).await?;
        if server.is_none() {
            server = self.port.get_server_from_tool_name(&name).await?;
        }
        let sanitized_name = if let Some(found) = &server {
            let resolved = self.port.resolve_display_name(&name, found).await?;
            let prefixes = iter_known_server_prefixes(found, &self.prefixes);
            match_known_server_prefix(&resolved, &prefixes, &self.prefixes)
                .map_or(resolved, |(_prefix, bare)| bare)
        } else {
            name.split_once(&self.prefixes.separator)
                .map_or_else(|| name.clone(), |(_prefix, bare)| bare.to_owned())
        };
        Ok(PreparedCall {
            name,
            call_id: details.call_id,
            server_name,
            arguments,
            sanitized_name,
            server,
            start: self.logging.now(),
        })
    }

    fn arguments(&self, input: Option<Json>) -> Result<BTreeMap<String, Json>, ExecuteError> {
        match input {
            None | Some(Json::Null) => Ok(BTreeMap::new()),
            Some(Json::Text(text)) => decode_responses_mcp_execute(text.as_bytes(), &self.limits),
            Some(Json::Object(fields)) => Ok(fields.into_iter().collect()),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_)) => {
                Err(ExecuteError::ArgumentType)
            }
        }
    }

    async fn log_success(
        &self,
        logger: &dyn ToolLog,
        result: CallToolResult,
        prepared: &PreparedCall,
    ) -> CallToolResult {
        let mut output = result;
        if logger.post_call(&output).await.is_ok() {
            match logger
                .post_mcp_tool_call(output.clone(), prepared.start, self.logging.now())
                .await
            {
                Ok(changed) => output = changed,
                Err(_failure) => {
                    tracing::error!("Failed to run post-call logging for MCP tool call");
                }
            }
        } else {
            tracing::error!("Failed to run post-call logging for MCP tool call");
        }
        if logger
            .success(&output, prepared.start, self.logging.now())
            .await
            .is_err()
        {
            tracing::error!("Failed to log MCP tool call success");
        }
        output
    }

    async fn failure(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        log: &LogRequest,
        failure: &ExecuteError,
    ) -> String {
        if input.context.proxy_logging && input.context.auth.is_some() {
            let logged = timeout(
                self.timeout,
                self.port.post_call_failure_hook(
                    log,
                    input.context,
                    failure,
                    self.settings.traceback_lines,
                ),
            )
            .await;
            if !matches!(logged, Ok(Ok(()))) {
                tracing::error!("Failed to log MCP tool call failure");
            }
        }
        match failure {
            ExecuteError::Pii { .. } => tracing::error!("BlockedPiiEntityError in MCP tool call"),
            ExecuteError::Guardrail { .. } => {
                tracing::error!("GuardrailRaisedException in MCP tool call");
            }
            ExecuteError::Http { .. } => tracing::error!("HTTPException in MCP tool call"),
            ExecuteError::Metadata { .. }
            | ExecuteError::Principal(_)
            | ExecuteError::Limit(_)
            | ExecuteError::Selection(_)
            | ExecuteError::ArgumentType
            | ExecuteError::UnofferedTool
            | ExecuteError::Timeout { .. }
            | ExecuteError::Transport { .. }
            | ExecuteError::Logging => tracing::error!("Error executing MCP tool call"),
        }
        failure.result_text()
    }
}
