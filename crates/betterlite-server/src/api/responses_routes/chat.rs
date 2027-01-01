use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_response_stream_items::{
    snapshot::StreamAssembly, sources::EventSources,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_chat_call::{
    completions::{CompletionBody, CompletionClient, CompletionOutput},
    handler::response_handler,
    records::{CallOutcome, CompletionArguments, ResponseCall, ResponseChatCall},
};
use betterlite_core::api::responses_create::{
    bridge::{BridgeCall, ChatBridge, Created, StampedResponse},
    error::BridgeError,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatFailure};
use betterlite_core::shadow_requests::surfaces::environment::{NoBridge, NoParameters};
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::request_params::ResponsesApiRequestParams;
use betterlite_openai::chat::{ChatRequest, execution::ChatError};
use betterlite_openai::text_completion_stream::without_nulls;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::{AssemblyError, response::Response};
use chrono::Utc;
use futures_util::{StreamExt as _, stream::BoxStream};
use indexmap::IndexMap;
use serde::de::Error as _;

use self::history::replay_session;
use super::provider::Provider;
use crate::app::inference::success_logging::{FullReply, chat_reply};

mod history;

// the chat answer a bridged create got; LiteLLM's inner acompletion logs it on the request's logging object, never the Responses body
pub(super) type BridgedReply = Arc<Mutex<Option<FullReply>>>;

#[async_trait]
impl ChatBridge<()> for Provider {
    async fn respond(
        &self,
        call: &BridgeCall<'_>,
        _context: (),
    ) -> Result<Created<()>, BridgeError> {
        let prepared = bridge_request(call)?;
        let deps = ResponseChatCall {
            completions: self,
            limits: ApiLimits::default(),
            cache: Arc::clone(&self.tool_calls),
            parameters: &NoParameters,
            probe: &NoBridge,
            route_all_openai_to_responses: false,
        };
        let request = ResponseCall {
            model: call.model,
            request: &prepared.request,
            custom_llm_provider: call.custom_llm_provider,
            stream: call.stream,
            extra_headers: prepared.headers.as_ref(),
            kwargs: &prepared.kwargs,
            logging: None,
            sources: EventSources::system(),
            context: Assembly {
                bridged: Arc::clone(&self.bridged),
            },
        };
        // aresponses stamps is_async, and only its handler restores the previous response's session
        let outcome = if call.is_async {
            replay_session(self, &deps, request).await?
        } else {
            response_handler(&deps, request)
                .await
                .map_err(|error| BridgeError {
                    message: error.to_string(),
                    class: None,
                })?
        };
        Ok(bridge_answer(outcome, call))
    }
}

struct BridgeRequest {
    request: ResponsesApiRequestParams,
    headers: Option<Json>,
    kwargs: IndexMap<String, Json>,
}

fn bridge_request(call: &BridgeCall<'_>) -> Result<BridgeRequest, BridgeError> {
    let mut fields = call.request.clone();
    fields.insert(
        String::from("model"),
        PromptJson::Text(call.model.to_owned()),
    );
    fields.insert(
        String::from("input"),
        transcode(call.input).map_err(|error| BridgeError {
            message: error.to_string(),
            class: None,
        })?,
    );
    Ok(BridgeRequest {
        request: transcode(&fields).map_err(|error| BridgeError {
            message: error.to_string(),
            class: None,
        })?,
        kwargs: transcode(call.kwargs).map_err(|error| BridgeError {
            message: error.to_string(),
            class: None,
        })?,
        headers: call
            .extra_headers
            .map(transcode)
            .transpose()
            .map_err(|error| BridgeError {
                message: error.to_string(),
                class: None,
            })?,
    })
}

fn bridge_answer(outcome: CallOutcome<Assembly>, call: &BridgeCall<'_>) -> Created<()> {
    match outcome {
        CallOutcome::Response(assembled) => Created::Responses(Box::new(StampedResponse {
            response: assembled.response,
            hidden: IndexMap::new(),
        })),
        CallOutcome::Stream(mut stream) => {
            let chunks = async_stream::stream! {
                    loop {
                        match stream.next_event_async().await {
                            Ok(Some(event)) => yield serde_json::to_vec(&event).map_err(|error| SourceFailure::Decode(error.to_string())),
                            Ok(None) => break,
                            Err(error) => { yield Err(SourceFailure::Decode(error.to_string())); break; }
                        }
                    }
                }.boxed();
            Created::Live(Box::new(CreateLive {
                setup: StreamSetup {
                    model: call.model.to_owned(),
                    custom_llm_provider: call.custom_llm_provider.unwrap_or("openai").to_owned(),
                    litellm_metadata: None,
                    request_data: None,
                    call_type: Some(String::from("responses")),
                },
                source: Box::new(ChatChunks(chunks)),
            }))
        }
    }
}

struct ChatChunks(BoxStream<'static, Result<Vec<u8>, SourceFailure>>);
#[async_trait]
impl PayloadSource for ChatChunks {
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        self.0.next().await
    }
}

// LiteLLM's acompletion consumes these and keeps them out of the provider body; ChatCalls reads them from the deployment
const CONNECTION_KEYS: [&str; 4] = ["api_base", "api_key", "ssl_verify", "timeout"];

impl CompletionClient for Provider {
    type Error = ChatFailure;
    async fn completion(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<CompletionOutput, ChatFailure> {
        let mut fields = arguments.fields.clone();
        fields.shift_remove("_skip_responses_api_bridge");
        for key in CONNECTION_KEYS {
            fields.shift_remove(key);
        }
        // the Responses pre-call writes the proxy's call id into the body; LiteLLM's own kwargs stay out of it
        fields.retain(|name, _value| !is_litellm_owned_kwarg(name));

        // Replayed assistant messages keep their role and repaired tool calls in the instance attributes.
        let messages = fields.get_mut("messages").and_then(JsonValue::as_array_mut);
        for message in messages.into_iter().flatten() {
            if message.get("role").is_none()
                && let Some(attrs) = message.pointer_mut("/__object__/attrs")
            {
                *message = without_nulls(attrs.take());
            }
        }
        let request: ChatRequest = serde_json::to_vec(&fields)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
        let calls = self.chat.as_ref().map_err(|error| ChatFailure::Internal {
            message: error.to_string(),
        })?;
        let control = calls.prepare(&request)?;
        let input = ChatCallInput {
            deployment: self.deployment.clone(),
            request: &request,
            logging: None,
        };
        if request.stream {
            let answer = calls.stream(input, control).await?;
            // CompletionBody carries HttpError, so a read failure that is not one is logged and ends the body as a timeout
            let body = answer
                .body
                .map(|read| {
                    read.map_err(|error| match error {
                        StreamReadError::Transport(source) => source,
                        StreamReadError::Timeout(_) => HttpError::Timeout,
                        StreamReadError::Provider(_)
                        | StreamReadError::Connection(_)
                        | StreamReadError::Encode(_)
                        | StreamReadError::Local(_)
                        | StreamReadError::Unsupported(_) => {
                            tracing::warn!(%error, "the bridged chat stream failed");
                            HttpError::Timeout
                        }
                    })
                })
                .boxed();
            return Ok(CompletionOutput::Stream(CompletionBody(body)));
        }
        let answer = calls.complete(input, control).await?;
        let decode = |source: serde_json::Error| ChatFailure::Route(ChatError::Decode { source });
        let response = serde_json::from_slice(&answer.body).map_err(decode)?;
        // the inner acompletion logs its own answer on the request's state, so the route logs this one in place of the Responses body
        let reply = chat_reply(&answer.body, Utc::now().fixed_offset()).map_err(decode)?;
        *self.bridged.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
        Ok(CompletionOutput::Response(Box::new(response)))
    }
}

// the bridged stream's assembly; the chat answer it assembles is what LiteLLM's inner acompletion logs for the request
struct Assembly {
    bridged: BridgedReply,
}

impl StreamAssembly for Assembly {
    fn assemble(
        &self,
        chunks: &[IndexMap<String, Json>],
    ) -> Result<Option<Response>, AssemblyError> {
        let decoded = chunks
            .iter()
            .map(transcode)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| serde_json::Error::custom(error.to_string()))?;
        let counter = CollectedCounter::bundled()
            .ok_or_else(|| serde_json::Error::custom("bundled tokenizer unavailable"))?;
        let assembled = assemble_collected(&decoded, &counter, Utc::now().timestamp())
            .map_err(|error| AssemblyError::from(serde_json::Error::custom(error.to_string())))?;
        if let Some(response) = &assembled {
            let reply = chat_reply(&serde_json::to_vec(response)?, Utc::now().fixed_offset())?;
            *self.bridged.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
        }
        Ok(assembled)
    }
}
