use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create::bridge::{Created, StampedResponse};
use betterlite_core::api::responses_file_search_loop::ports::{
    FollowUpRequest, ResponsesFollowUp, SearchRequest, VectorStoreSearches,
};
use betterlite_core::api::responses_file_search_loop::records::ClockSource;
use betterlite_core::api::responses_mcp_discovery::records::{GuardrailContext, McpRequestContext};
use betterlite_core::api::responses_mcp_dispatch::records::{
    DispatchCall, DispatchDiscovery, DispatchExecution, DispatchRequest, DispatchSettings,
    FileSearchCallParams, FileSearchDispatch, ResponsesMcpDispatchInput,
};
use betterlite_core::api::responses_mcp_dispatch::{
    GatewayCreate, RefetchTools, ResponsesMcpDispatch,
};
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_followup::records::{
    IdSource, MetadataAuth, StreamingAuth,
};
use betterlite_core::api::responses_mcp_results::McpToolResult;
use betterlite_core::api::responses_mcp_stream_loop::records::ToolExecutor;
use betterlite_core::api::responses_mcp_stream_round::error::StreamError;
use betterlite_core::api::responses_mcp_stream_round::log::NoLog;
use betterlite_core::api::responses_mcp_stream_round::provider::{InitialAnswer, InitialProvider};
use betterlite_core::api::responses_parameters::mcp_headers::McpHeaders;
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreSearchResponse, VectorStoreSearchResult,
};
use betterlite_oracle_helper_api::error::HelperError;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::runtime::Builder;

use super::input::{Input, Script};
use super::view;

// the case's scripted answers behind every port the dispatch reads
pub(super) struct Fakes {
    responses: Mutex<VecDeque<ResponsesApiResponse>>,
    search_results: Vec<VectorStoreSearchResult>,
    refetched_tools: Vec<McpTool>,
    create_calls: Mutex<Vec<DispatchCall>>,
    provider_params: Mutex<Vec<ParameterMap>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the scripted dependency could not answer")]
pub(super) struct ScriptedFailure;

impl Fakes {
    fn new(script: &Script, refetched_tools: Vec<McpTool>) -> Result<Self, Box<HelperError>> {
        let mut responses: VecDeque<ResponsesApiResponse> = VecDeque::new();
        for value in &script.responses {
            let response = serde_json::from_value(value.clone())
                .map_err(|error| helper_error(&error.to_string()))?;
            responses.push_back(response);
        }
        Ok(Self {
            responses: Mutex::new(responses),
            search_results: script.search_results.clone(),
            refetched_tools,
            create_calls: Mutex::new(Vec::new()),
            provider_params: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn create_calls(&self) -> Result<Vec<DispatchCall>, Box<HelperError>> {
        let calls = self
            .create_calls
            .lock()
            .map_err(|error| helper_error(&error.to_string()))?;
        Ok(calls.clone())
    }

    pub(super) fn provider_params(&self) -> Result<Vec<ParameterMap>, Box<HelperError>> {
        let params = self
            .provider_params
            .lock()
            .map_err(|error| helper_error(&error.to_string()))?;
        Ok(params.clone())
    }
}

#[async_trait]
impl GatewayCreate for Fakes {
    type Error = ScriptedFailure;

    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, ScriptedFailure> {
        self.create_calls
            .lock()
            .map_err(|_error| ScriptedFailure)?
            .push(call.clone());
        Ok(Created::Responses(Box::new(StampedResponse {
            response: self
                .responses
                .lock()
                .map_err(|_error| ScriptedFailure)?
                .pop_front()
                .ok_or(ScriptedFailure)?,
            hidden: HiddenParams::new(),
        })))
    }
}

#[async_trait]
impl ResponsesFollowUp for Fakes {
    type Error = ScriptedFailure;

    async fn call(
        &self,
        _request: FollowUpRequest<'_>,
    ) -> Result<ResponsesApiResponse, ScriptedFailure> {
        self.responses
            .lock()
            .map_err(|_error| ScriptedFailure)?
            .pop_front()
            .ok_or(ScriptedFailure)
    }
}

#[async_trait]
impl VectorStoreSearches for Fakes {
    type Error = ScriptedFailure;

    async fn asearch(
        &self,
        _request: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, ScriptedFailure> {
        let object = None;
        let search_query = None;
        let data = Some(self.search_results.clone());
        let extra = BTreeMap::new();
        Ok(VectorStoreSearchResponse {
            object,
            search_query,
            data,
            extra,
        })
    }
}

#[async_trait]
impl RefetchTools for Fakes {
    type Error = ScriptedFailure;

    async fn refetch(
        &self,
        _input: &ResponsesMcpDispatchInput,
    ) -> Result<Vec<McpTool>, ScriptedFailure> {
        Ok(self.refetched_tools.clone())
    }
}

#[async_trait]
impl ToolExecutor for Fakes {
    async fn execute_tools(
        &self,
        _input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl InitialProvider for Fakes {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.provider_params
            .lock()
            .map_err(|_error| stream_failure("the scripted provider lock was poisoned"))?
            .push(params.clone());
        let response = self
            .responses
            .lock()
            .map_err(|_error| stream_failure("the scripted responses ran out"))?
            .pop_front()
            .ok_or_else(|| stream_failure("the scripted responses ran out"))?;
        Ok(InitialAnswer::Complete(Box::new(response)))
    }
}

pub(super) fn run(input: &Input) -> Result<serde_json::Value, Box<HelperError>> {
    let fakes = Arc::new(Fakes::new(&input.script, input.refetched_tools.clone())?);
    let provider = Arc::clone(&fakes);
    let ids: IdSource = Arc::new(|| String::from("0123456789abcdef0123456789abcdef"));
    let clock: ClockSource = Arc::new(|| Decimal::from(1_700_000_000_i64));
    let service = ResponsesMcpDispatch {
        create: fakes.as_ref(),
        executor: fakes.as_ref(),
        follow_up: fakes.as_ref(),
        searches: fakes.as_ref(),
        refetch: fakes.as_ref(),
        provider,
        round_log: Arc::new(NoLog),
        ids,
        clock,
        limits: ApiLimits::default(),
        settings: DispatchSettings {
            client_side_auth_header_name: String::from("x-mcp-auth"),
        },
    };
    let call = service_input(input);
    let runtime = Builder::new_current_thread()
        .build()
        .map_err(|error| helper_error(&error.to_string()))?;
    let result = runtime
        .block_on(service.run(&call))
        .map_err(|error| helper_error(&error.to_string()))?;
    view::render(&result, &fakes)
}

fn service_input(input: &Input) -> ResponsesMcpDispatchInput {
    ResponsesMcpDispatchInput {
        request: DispatchRequest {
            input: input.request.input.clone(),
            model: input.request.model.clone(),
            previous_response_id: input.request.previous_response_id.clone(),
        },
        call: input.call.clone(),
        kwargs: input.kwargs.clone(),
        tools: input.tools.clone(),
        served_names: input.served_names.clone(),
        discovery: DispatchDiscovery {
            context: request_context(),
            tools: input.discovery_tools.clone(),
            tool_server_map: input.tool_server_map.clone(),
        },
        auth: StreamingAuth {
            direct: None,
            metadata: MetadataAuth::Absent,
        },
        execution: DispatchExecution::default(),
        file_search: FileSearchDispatch {
            has_file_search_tool: input.file_search,
            provider: None,
            use_chat_completions_api: false,
            call: FileSearchCallParams::default(),
        },
        skip_mcp_handler: input.skip_mcp_handler,
    }
}

fn request_context() -> McpRequestContext<UserAPIKeyAuth> {
    McpRequestContext {
        user_api_key_auth: None,
        headers: McpHeaders {
            auth_header: None,
            server_auth_headers: None,
            oauth2_headers: None,
            raw_headers: None,
        },
        request_tags: Vec::new(),
        litellm_trace_id: Some(String::from("trace-1")),
        litellm_call_id: Some(String::from("call-1")),
        guardrail_context: GuardrailContext {
            model: None,
            metadata: IndexMap::new(),
        },
    }
}

fn stream_failure(message: &str) -> StreamError {
    StreamError {
        status_code: None,
        message: String::from(message),
    }
}

pub(super) fn helper_error(message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_owned(),
    })
}
