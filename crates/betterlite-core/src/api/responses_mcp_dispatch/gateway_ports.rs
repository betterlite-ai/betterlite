use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_context::non_default_params::Params as BetterliteParams;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_input::{ResponsesInput, ResponsesTool};
use serde::Deserialize;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimits;
use crate::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use crate::api::responses_create::bridge::Created;
use crate::api::responses_create_http::config::Params;
use crate::api::responses_create_http::service::CreateLive;
use crate::api::responses_file_search_loop::ports::{FollowUpRequest, ResponsesFollowUp};
use crate::api::responses_json::json_value;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::ExecutionLog;
use crate::api::responses_mcp_execute::{
    McpToolExecution, ResponsesMcpExecute, ResponsesMcpExecuteInput,
};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_loop::records::ToolExecutor;
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::provider::{
    InitialAnswer, InitialProvider, PayloadEvents, ProviderStream,
};
use crate::api::responses_provider_selection::ParameterMap;

use super::GatewayCreate;
use super::adapter::dispatch_call;
use super::records::DispatchCall;

// B947's follow-up port over a caller's GatewayCreate, for the emulated file search and the tool round
pub struct GatewayFollowUp<'deps, Create> {
    pub create: &'deps Create,
}

// B953's initial provider over a caller's GatewayCreate: the round's first provider call is a create too
pub struct GatewayInitialProvider<'deps, Create> {
    pub create: &'deps Create,
}

// B950's executor with owned ports, since the stream loop needs a 'static executor it can hold
pub struct OwnedMcpExecute {
    pub port: Arc<dyn McpToolExecution>,
    pub logging: Arc<dyn ExecutionLog>,
    pub settings: Settings,
    pub limits: ApiLimits,
    pub prefixes: PrefixPolicy,
    pub timeout: Duration,
}

#[derive(Debug, Error)]
pub enum GatewayPortError<CreateFailure> {
    #[error("the gateway create call failed")]
    Create(#[source] CreateFailure),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error("the gateway create call answered something that is not a Responses response")]
    UnexpectedAnswer,
}

#[async_trait]
impl<Create> ResponsesFollowUp for GatewayFollowUp<'_, Create>
where
    Create: GatewayCreate,
{
    type Error = GatewayPortError<Create::Error>;

    async fn call(
        &self,
        request: FollowUpRequest<'_>,
    ) -> Result<ResponsesApiResponse, Self::Error> {
        let call = dispatch_call(&request)?;
        match self
            .create
            .create(&call)
            .await
            .map_err(GatewayPortError::Create)?
        {
            Created::Responses(stamped) => Ok(stamped.response),
            Created::Raw(_) | Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(GatewayPortError::UnexpectedAnswer)
            }
        }
    }
}

// the stream round's request parameters back in the shape GatewayCreate reads, with the round's stream on
#[derive(Deserialize)]
struct StreamCall {
    input: ResponsesInput,
    model: String,
    #[serde(default)]
    tools: Option<Vec<ResponsesTool>>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(flatten)]
    params: ParameterMap,
}

#[async_trait]
impl<Create> InitialProvider for GatewayInitialProvider<'_, Create>
where
    Create: GatewayCreate,
{
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        let call = stream_call(params).map_err(|error| stream_failure(error.to_string()))?;
        let created = self
            .create
            .create(&call)
            .await
            .map_err(|error| stream_failure(error.to_string()))?;
        match created {
            Created::Live(live) => Ok(InitialAnswer::Stream(provider_stream(live))),
            Created::Responses(stamped) => Ok(InitialAnswer::Complete(Box::new(stamped.response))),
            Created::Raw(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(stream_failure(String::from(
                    "the gateway create call answered something a stream round cannot read",
                )))
            }
        }
    }
}

fn stream_call(params: &ParameterMap) -> Result<DispatchCall, ResponseRewriteError> {
    let mut call: StreamCall = transcode(params)?;
    call.params
        .insert(String::from("stream"), JsonValue::Bool(true));
    Ok(DispatchCall {
        input: call.input,
        model: call.model,
        tools: call.tools,
        previous_response_id: call.previous_response_id,
        params: call.params,
    })
}

fn provider_stream(live: Box<CreateLive>) -> ProviderStream {
    let CreateLive { setup, source } = *live;
    ProviderStream {
        stream: Box::new(PayloadEvents { source }),
        model: Some(setup.model),
        litellm_metadata: setup.litellm_metadata.map(metadata_params),
        custom_llm_provider: Some(setup.custom_llm_provider),
        label: String::from("ResponsesAPIStreamingIterator"),
    }
}

// the create handler's metadata map in the JsonValue form B953's round keeps
fn metadata_params(params: Params) -> BetterliteParams {
    params
        .into_iter()
        .map(|(name, value)| (name, json_value(&value)))
        .collect()
}

const fn stream_failure(message: String) -> StreamError {
    StreamError {
        status_code: None,
        message,
    }
}

#[async_trait]
impl ToolExecutor for OwnedMcpExecute {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        // the config section is not Clone, so the executor rebuilds the one field B950 carries
        let settings = Settings {
            traceback_lines: self.settings.traceback_lines,
        };
        let execute = ResponsesMcpExecute {
            port: self.port.as_ref(),
            logging: self.logging.as_ref(),
            settings,
            limits: self.limits,
            prefixes: self.prefixes.clone(),
            timeout: self.timeout,
        };
        Ok(execute.execute(input).await?.tool_results)
    }
}

mod tests;
