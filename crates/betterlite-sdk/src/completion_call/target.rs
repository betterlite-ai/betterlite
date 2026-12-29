use super::error::{CompletionCallError, MockInput, into_call_error, mock_input, optional_kwarg};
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
use betterlite_streaming::provider_chunk_decode::wrapper::{StreamSetup, StreamWrapper};
use betterlite_streaming::stream_chunk_shaping::creation;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, JsonValue};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use std::sync::Arc;
use uuid::Uuid;
type MockResult = Result<CallOutcome, CompletionCallError>;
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
            PreparedCompletion::Mock(call) => {
                let tagged = mock_input(&call.call.kwargs, self.stream_bytes)?;
                match tagged.filter(|_| call.call.stream) {
                    Some(MockInput::Chunk(raw)) => self.chunk_mock(&call, raw, acompletion).await,
                    Some(MockInput::Response(body)) => Ok(CallOutcome::Response(body.clone())),
                    None => self.mock_call(&call),
                }
            }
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
    fn mock_call(&self, call: &MockCall) -> Result<CallOutcome, CompletionCallError> {
        let mock_response: Option<MockResponse> = optional_kwarg(&call.call, "mock_response")?;
        let tool_calls: Option<Vec<MockToolCall>> = optional_kwarg(&call.call, "mock_tool_calls")?;
        let choice_count = call
            .call
            .choice_count
            .and_then(|count| u32::try_from(count).ok());
        let Some(mut plan) = resolve_mock(
            None,
            mock_response.as_ref(),
            tool_calls.as_deref(),
            choice_count,
        ) else {
            return Err(CompletionCallError::MissingMock);
        };
        plan.prompt_tokens = call.prompt_tokens.map(u64::try_from).and_then(Result::ok);
        let id = format!("chatcmpl-{}", self.ids.next_call_id());
        let created = u64::try_from(self.clock.now().timestamp()).unwrap_or(0);
        if call.call.stream {
            let mock::chat::ChatAnswer::Content(content) = mock::chat::answer(&plan)? else {
                return Err(CompletionCallError::from(MockError::ObjectStream));
            };
            let spec = mock::stream::StreamSpec {
                content,
                choice_count: plan.choice_count,
                model: &call.call.model,
                id: &id,
                created,
            };
            let chunks: Vec<_> = mock::stream::chunks(&spec).collect();
            let body = serde_json::to_value(chunks).and_then(serde_json::from_value)?;
            return Ok(mock_stream(body));
        }
        let response =
            mock::chat::response(&plan, self.mock.usage, &call.call.model, &id, created)?;
        let encoded = serde_json::to_value(&response)?;
        Ok(CallOutcome::Response(serde_json::from_value(encoded)?))
    }
    fn mock_wrapper(&self, request: &PreparedCall) -> Result<StreamWrapper, CompletionCallError> {
        let created = self.clock.now().timestamp();
        let mut info = optional_kwarg::<JsonObject>(request, "model_info")?.unwrap_or_default();
        let model_id = info.remove("id").unwrap_or(JsonValue::Null);
        // Mock logging retains the empty API base from function setup even for a routed deployment.
        let provider = request.custom_llm_provider.as_deref().unwrap_or("openai");
        let logged = JsonValue::String(provider.to_owned());
        let headers = JsonValue::Object(JsonObject::new());
        let timestamp = JsonValue::Number(serde_json::Number::from(created));
        let hidden = JsonObject::from([
            ("model_id".to_owned(), model_id),
            ("api_base".to_owned(), JsonValue::String(String::new())),
            ("custom_llm_provider".to_owned(), logged),
            ("additional_headers".to_owned(), headers),
            ("response_cost".to_owned(), JsonValue::Null),
            ("created_at".to_owned(), timestamp),
        ]);
        let merge = optional_kwarg(request, "merge_reasoning_content_in_choices")?;
        let options = request.non_default_params.get("stream_options");
        let setup = StreamSetup {
            model: request.model.clone(),
            stream_options: serde_json::from_value(serde_json::to_value(options)?)?,
            merge_reasoning_in_choices: merge.unwrap_or(false),
            is_function_call: false,
            base_hidden_params: hidden,
            repeated_chunk_limit: 1,
            // StreamSetup accepts function pointers only. The target seeds the timestamps and ID.
            now: || creation::StreamInstant {
                seconds: 0,
                timestamp: 0.0,
            },
            next_id: Uuid::nil,
        };
        let mut wrapper = StreamWrapper::new("openai", setup);
        wrapper.shaper.created = Some(created);
        Ok(wrapper)
    }
    async fn chunk_mock(&self, call: &MockCall, supplied: &Json, is_async: bool) -> MockResult {
        let request = &call.call;
        let provider = request.custom_llm_provider.as_deref().unwrap_or("openai");
        let mut wrapper = self.mock_wrapper(request)?;
        let raw: JsonObject = serde_json::from_value(serde_json::to_value(supplied)?)?;
        if !raw.contains_key("id") {
            wrapper.shaper.response_id = Some(format!("chatcmpl-{}", self.ids.next_call_id()));
        }
        let reported = raw.contains_key("usage");
        let mut delta = mock::chat::supplied_chunk(&mut wrapper, JsonValue::Object(raw), is_async)?;
        if provider != "openai" {
            wrapper.shaper.model = format!("{provider}/{}", request.model);
            if let (true, Some(item)) = (reported, &mut delta) {
                item.model.clone_from(&wrapper.shaper.model);
            }
        }
        let hidden = wrapper.shaper.progress.sent_last_chunk && !wrapper.has_stream_options;
        let mut chunks: Vec<_> = delta.into_iter().collect();
        while let Some(item) = wrapper.finish().transpose()? {
            chunks.push(item);
        }
        let final_chunk = chunks.last_mut();
        if let Some(last) = final_chunk.filter(|item| hidden || item.usage.is_some()) {
            let history = wrapper.shaper.chunks;
            if let Some(first) = history.first() {
                creation::stamp_served_service_tier(last, first);
            }
            let messages = serde_json::from_value(serde_json::to_value(&request.messages)?)?;
            let usage = mock::chat::stream_usage(history, messages, call.prompt_tokens).await?;
            if hidden {
                let value = serde_json::from_value(serde_json::to_value(usage)?)?;
                last.hidden_params.insert("usage".to_owned(), value);
            } else {
                last.usage = usage;
            }
        }
        let body = serde_json::to_value(chunks).and_then(serde_json::from_value)?;
        Ok(mock_stream(body))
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
        let _mock = mock_input(&request, self.stream_bytes)
            .map_err(|error| into_call_error(&error, "", "", &self.redactor))?;
        let encoded = serde_json::to_value(&request).map_err(|error| {
            into_call_error(&CompletionCallError::from(error), "", "", &self.redactor)
        })?;
        let args: CompletionArgs = serde_json::from_value(encoded).map_err(|error| {
            into_call_error(&CompletionCallError::from(error), "", "", &self.redactor)
        })?;
        let model = args.model.clone().unwrap_or_default();
        let prepared = prepare_completion(&args, &self.settings, &self.ports)
            .await
            .map_err(CompletionCallError::from)
            .map_err(|error| into_call_error(&error, &model, "", &self.redactor))?;
        let enriched = enrich_prepared(prepared, &request);
        Box::pin(self.run(enriched, self, false, logging))
            .await
            .map_err(|error| {
                if let CompletionCallError::Call(inner) = &error {
                    return inner.clone();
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
fn mock_stream(model_response: Json) -> CallOutcome {
    CallOutcome::ChatStream(ChatStream {
        model_response,
        json_mode: false,
        converted_from_mock: true,
        additional_headers: AdditionalHeaders::new(),
    })
}
