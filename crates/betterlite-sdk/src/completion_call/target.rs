use super::error::{CompletionCallError, into_call_error};
use super::ports::{McpLoopRunner, Sleeper};
use super::{request, retry};
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::completion_request::args::{CompletionArgs, CompletionSettings};
use crate::completion_request::call::{MockCall, ModelListCall, PreparedCall, PreparedCompletion};
use crate::completion_request::ports::CompletionPorts;
use crate::completion_request::prepare_completion;
use crate::mcp_loop::enrich_prepared;
use async_trait::async_trait;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_config::sections::mock_response::{MockResponse, MockToolCall};
use betterlite_core::dispatch::Dispatch;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::mock;
use betterlite_core::operation::chat::ChatCall;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::MockSettings;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::provider_chunk_decode::wrapper::{self, StreamSetup, StreamWrapper};
use betterlite_streaming::stream_chunk_shaping::creation;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use bytes::BufMut as _;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{from_value, to_value};
use std::{mem::take, sync::Arc};
use uuid::Uuid;
pub(crate) const MAX_MODEL_LIST_DEPLOYMENTS: usize = 100;
const MODEL_LIST_CONCURRENCY: usize = 10;
pub struct CompletionTarget<'ports> {
    pub settings: CompletionSettings,
    pub ports: CompletionPorts<'ports>,
    pub dispatch: Arc<Dispatch>,
    pub calls: Arc<dyn ChatCall>,
    pub mock: MockSettings,
    pub ids: Arc<dyn IdSource>,
    pub clock: Arc<dyn WrapperClock>,
    pub redactor: Redactor,
    pub mcp: &'ports dyn McpLoopRunner,
    pub sleeper: &'ports dyn Sleeper,
    pub stream_bytes: usize,
}
impl CompletionTarget<'_> {
    pub(crate) async fn run(
        &self,
        prepared: PreparedCompletion,
        target: &dyn CallTarget,
        acompletion: bool,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CompletionCallError> {
        match prepared {
            PreparedCompletion::Dispatch(call) => self.dispatch_call(&call).await,
            PreparedCompletion::ResponsesBridge(call) => Self::bridge_call(&call),
            PreparedCompletion::McpLoop(call) => self.mcp.run(&call, target, acompletion).await,
            PreparedCompletion::Mock(call) => self.mock_call(&call).await,
            PreparedCompletion::Fallbacks(call) => {
                super::fallbacks::run_fallbacks(self, call, logging, self.ids.as_ref()).await
            }
            PreparedCompletion::ModelList(call) => self.model_list(call, logging).await,
        }
    }
    pub(crate) async fn dispatch_call(
        &self,
        call: &PreparedCall,
    ) -> Result<CallOutcome, CompletionCallError> {
        if call.custom_llm_provider.as_deref() == Some("palm") {
            return Err(CompletionCallError::Palm);
        }
        let body = request::chat_body(call)?;
        let operation =
            request::chat_operation(call, &body, Arc::clone(&self.calls), self.ids.as_ref())?;
        request::execute(
            &self.dispatch,
            operation,
            call.timeout.as_ref(),
            self.stream_bytes,
        )
        .await
    }
    fn bridge_call(call: &PreparedCall) -> Result<CallOutcome, CompletionCallError> {
        if call.custom_llm_provider.as_deref() == Some("palm") {
            return Err(CompletionCallError::Palm);
        }
        // the target holds no port to the Responses create pipeline, so the bridge answers as the stub entry did
        Err(CompletionCallError::Dispatch(DispatchError::NotBuilt {
            entry: "responses",
        }))
    }
    async fn mock_call(&self, call: &MockCall) -> Result<CallOutcome, CompletionCallError> {
        let request = &call.call;
        if request.stream
            && let Some(Json::Object(fields)) = request.kwargs.get("mock_response")
        {
            if let Some(chunk) = fields.get("model_response_stream") {
                return self.chunk_mock(call, chunk).await;
            }
            if let Some(response) = fields.get("model_response") {
                let body = bounded_chunk(response, self.stream_bytes)?;
                return Ok(CallOutcome::Response(body));
            }
        }
        let mock_response: Option<MockResponse> = optional_kwarg(request, "mock_response")?;
        let tool_calls: Option<Vec<MockToolCall>> = optional_kwarg(request, "mock_tool_calls")?;
        let choice_count = request.choice_count.map(u32::try_from).and_then(Result::ok);
        let reply = mock_response.as_ref();
        let mut plan = resolve_mock(None, reply, tool_calls.as_deref(), choice_count)
            .ok_or(CompletionCallError::MissingMock)?;
        plan.prompt_tokens = call.prompt_tokens.map(u64::try_from).and_then(Result::ok);
        let id = format!("chatcmpl-{}", self.ids.next_call_id());
        let created = u64::try_from(self.clock.now().timestamp()).unwrap_or(0);
        if request.stream {
            let mock::chat::ChatAnswer::Content(content) = mock::chat::answer(&plan)? else {
                return Err(CompletionCallError::from(MockError::ObjectStream));
            };
            let spec = mock::stream::StreamSpec {
                content,
                choice_count: plan.choice_count,
                model: &request.model,
                id: &id,
                created,
            };
            return mock_stream(&mock::stream::chunks(&spec).collect::<Vec<_>>());
        }
        let response = mock::chat::response(&plan, self.mock.usage, &request.model, &id, created)?;
        Ok(CallOutcome::Response(from_value(to_value(response)?)?))
    }
    async fn chunk_mock(
        &self,
        call: &MockCall,
        supplied: &Json,
    ) -> Result<CallOutcome, CompletionCallError> {
        let raw = bounded_chunk(supplied, self.stream_bytes)?;
        let request = &call.call;
        let merge = request.kwargs.get("merge_reasoning_content_in_choices");
        let options = request.non_default_params.get("stream_options");
        let setup = StreamSetup {
            model: request.model.clone(),
            stream_options: from_value(to_value(options)?)?,
            merge_reasoning_in_choices: matches!(merge, Some(Json::Bool(true))),
            is_function_call: false,
            base_hidden_params: JsonObject::new(),
            repeated_chunk_limit: 1,
            now: creation::system_instant,
            next_id: Uuid::new_v4,
        };
        let mut wrapper = StreamWrapper::new("openai", setup);
        wrapper.shaper.created = Some(self.clock.now().timestamp());
        let delta = mock::chat::supplied_chunk(&mut wrapper, raw, call.acompletion)?;
        let mut chunks: Vec<_> = delta.into_iter().collect();
        let provider = request.custom_llm_provider.as_deref().unwrap_or("openai");
        if provider != "openai" {
            wrapper.shaper.model = format!("{provider}/{}", request.model);
        }
        while let Some(mut item) = wrapper.finish().transpose()? {
            if item.usage.is_some()
                && let Some(first) = wrapper.shaper.chunks.first()
            {
                creation::stamp_served_service_tier(&mut item, first);
                let messages = from_value(to_value(&request.messages)?)?;
                let history = take(&mut wrapper.shaper.chunks);
                item.usage = mock::chat::stream_usage(history, messages, call.prompt_tokens).await;
            }
            chunks.push(item);
        }
        mock_stream(&chunks)
    }
    async fn model_list(
        &self,
        call: ModelListCall,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CompletionCallError> {
        let deployment_count = call.deployments.len();
        if deployment_count > MAX_MODEL_LIST_DEPLOYMENTS {
            return Err(CompletionCallError::TooManyDeployments {
                count: deployment_count,
                maximum: MAX_MODEL_LIST_DEPLOYMENTS,
            });
        }
        let mut base = request::args_to_map(&call.args)?;
        base.shift_remove("model_list");
        let mut entries = call.deployments.into_iter();
        let mut attempts = FuturesUnordered::new();
        for entry in entries.by_ref().take(MODEL_LIST_CONCURRENCY) {
            base.extend(entry);
            attempts.push(self.call(base.clone(), logging));
        }
        let mut last_failure: Option<CompletionCallError> = None;
        while let Some(result) = attempts.next().await {
            match result {
                Ok(outcome) if matches!(&outcome, CallOutcome::Response(Json::Null)) => {}
                Ok(outcome) => return Ok(outcome),
                Err(error) => last_failure = Some(CompletionCallError::Call(error)),
            }
            if let Some(entry) = entries.next() {
                base.extend(entry);
                attempts.push(self.call(base.clone(), logging));
            }
        }
        Err(last_failure.unwrap_or(CompletionCallError::NoModelListAnswer))
    }
}
#[async_trait]
impl CallTarget for CompletionTarget<'_> {
    fn name(&self) -> &'static str {
        "completion"
    }
    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let args: CompletionArgs = to_value(&request).and_then(from_value).map_err(|error| {
            into_call_error(&CompletionCallError::from(error), "", "", &self.redactor)
        })?;
        let model = args.model.clone().unwrap_or_default();
        let prepared = prepare_completion(&args, &self.settings, &self.ports)
            .await
            .map_err(|error| {
                let source = CompletionCallError::from(error);
                into_call_error(&source, &model, "", &self.redactor)
            })?;
        let enriched = enrich_prepared(prepared, &request);
        Box::pin(self.run(enriched, self, false, logging))
            .await
            .map_err(|error| {
                if let CompletionCallError::Call(inner) = error {
                    return inner;
                }
                into_call_error(&error, &model, "", &self.redactor)
            })
    }
    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        retry::with_retries(self, request, logging, self.sleeper).await
    }
}
fn bounded_chunk<T: DeserializeOwned>(
    chunk: &Json,
    limit: usize,
) -> Result<T, CompletionCallError> {
    if let Json::Object(fields) = chunk
        && let Some(Json::List(choices)) = fields.get("choices")
    {
        let count = u32::try_from(choices.len()).unwrap_or(u32::MAX);
        if count > mock::chat::MAX_MOCK_CHOICES {
            let error = MockError::TooManyChoices {
                count,
                limit: mock::chat::MAX_MOCK_CHOICES,
            };
            return Err(CompletionCallError::Mock(error));
        }
    }
    let mut buffer = Vec::new().limit(limit).writer();
    serde_json::to_writer(&mut buffer, chunk).map_err(|_error| CompletionCallError::Field {
        field: "mock_response",
    })?;
    Ok(serde_json::from_slice(&buffer.into_inner().into_inner())?)
}
impl From<wrapper::WrapperError> for CompletionCallError {
    fn from(error: wrapper::WrapperError) -> Self {
        match error {
            wrapper::WrapperError::Usage(source) => Self::Body(source),
            wrapper::WrapperError::Chunk(source) => Self::Dispatch(DispatchError::Rejected {
                status: 400,
                error_type: source.class().to_owned(),
                param: Some("mock_response".to_owned()),
                code: "invalid_request_error".to_owned(),
                message: source.to_string(),
            }),
        }
    }
}
fn mock_stream<T: Serialize>(chunks: &[T]) -> Result<CallOutcome, CompletionCallError> {
    Ok(CallOutcome::ChatStream(ChatStream {
        model_response: from_value(to_value(chunks)?)?,
        json_mode: false,
        converted_from_mock: true,
        additional_headers: AdditionalHeaders::new(),
    }))
}
fn optional_kwarg<T: DeserializeOwned>(
    call: &PreparedCall,
    name: &'static str,
) -> Result<Option<T>, CompletionCallError> {
    let encoded = to_value(call.kwargs.get(name))?;
    from_value(encoded).map_err(|_error| CompletionCallError::Field { field: name })
}
