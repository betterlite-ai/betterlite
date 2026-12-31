use axum::http::HeaderMap;
use betterlite_core::operation::chat::{
    ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer, TextCallMode,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::completion_chat_bridge::{answer, text_endpoint_model, text_request};
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::request::prepared::PreparedText;
use betterlite_openai::text_completion_execution::{
    CompletionCallAnswer, CompletionSend, CompletionStreamAnswer,
};
use betterlite_openai::text_completion_stream::{DONE_FRAME, chat_chunk};
use betterlite_openai::text_completion_transport::logging::{
    CompletionLogger, PostCallRecord, PreCallRecord, StreamDefaults,
};
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use futures_util::stream::{self, StreamExt as _};

use super::TimedProvider;

// The transport calls this hook only after it has converted the messages to a prompt.
impl CompletionLogger for &TimedProvider {
    fn pre_call(&mut self, record: PreCallRecord) -> Result<(), PrePostError> {
        TracingCompletionLog.pre_call(record)?;
        self.record_start();
        Ok(())
    }

    fn post_call(&mut self, record: PostCallRecord) {
        TracingCompletionLog.post_call(record);
    }

    fn stream_defaults(&self) -> StreamDefaults {
        TracingCompletionLog.stream_defaults()
    }
}

pub(super) async fn dispatch(
    provider: &TimedProvider,
    call: ChatCallInput<'_>,
    mode: TextCallMode,
) -> Result<ChatResult, ChatFailure> {
    let calls = &provider.calls;
    let deployment = &call.deployment;
    let model = text_endpoint_model(deployment).ok_or(ChatFailure::Mismatched)?;
    let request = text_request(deployment, call.request, &model)
        .and_then(PreparedText::from_chat)
        .map_err(failure)?;
    let mut logger = provider;
    let send = CompletionSend {
        deployment,
        request,
        streamed: matches!(mode, TextCallMode::Streamed),
        redactor: &calls.executor.redactor,
        logger: &mut logger,
    };
    let reply = calls.completion.send(send).await.map_err(failure)?;
    match reply {
        CompletionCallAnswer::Buffered(buffered) => {
            let TextCallMode::Buffered { convert } = mode else {
                return Err(ChatFailure::Mismatched);
            };
            let name = call.request.model.as_deref();
            let body = if convert {
                let created = i64::try_from((calls.executor.clock)()).unwrap_or(i64::MAX);
                answer::chat_completion_body(&buffered.response, created, name)
            } else {
                answer::text_completion_body(&buffered.response, name)
            }
            .map_err(failure)?;
            Ok(ChatResult::Completion(ChatCompletionAnswer {
                body,
                upstream_headers: HeaderMap::new(),
                upstream_time: buffered.upstream_time,
            }))
        }
        CompletionCallAnswer::Streamed(answer) => Ok(streamed(call.request, answer)),
    }
}

fn streamed(request: &ChatRequest, answer: CompletionStreamAnswer) -> ChatResult {
    let model = request.model.clone().unwrap_or_default();
    let include_usage = request
        .stream_options
        .as_ref()
        .is_some_and(|options| options.include_usage == Some(true));
    let state = Some((answer.stream, model));
    let body = stream::try_unfold(state, move |pending| async move {
        let Some((mut source, name)) = pending else {
            return Ok(None);
        };
        if let Some(frame) = next_frame(&mut source, &name, include_usage).await? {
            return Ok(Some((frame, Some((source, name)))));
        }
        Ok(Some((DONE_FRAME.as_bytes().to_vec(), None)))
    });
    ChatResult::Stream(ChatStreamAnswer {
        body: body.boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: answer.upstream_time,
    })
}

async fn next_frame(
    source: &mut CompletionStream,
    model: &str,
    include_usage: bool,
) -> Result<Option<Vec<u8>>, HttpError> {
    while let Some(item) = source.next().await {
        let chunk = item.map_err(|error| {
            tracing::warn!(message = %error, "the text provider stream failed");
            HttpError::Timeout
        })?;
        let frame = chat_chunk(&chunk, model, include_usage).map_err(|error| {
            tracing::warn!(message = %error, "the text chunk could not be written");
            HttpError::Timeout
        })?;
        if let Some(value) = frame {
            return Ok(Some(format!("data: {value}\n\n").into_bytes()));
        }
    }
    Ok(None)
}

fn failure(error: CompletionFailure) -> ChatFailure {
    let CompletionFailure {
        status,
        error_type,
        message,
        param,
    } = error;
    let envelope = ErrorObject {
        message,
        error_type: error_type.map_or(WireField::Null, WireField::Text),
        param: param.map_or(WireField::Null, WireField::Text),
        code: WireField::Null,
    };
    let response = serde_json::to_vec(&ErrorResponse { error: envelope });
    let route = match response {
        Err(source) => ChatError::Encode { source },
        Ok(body) => ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status,
                body,
                headers: HeaderMap::new(),
            }),
        },
    };
    ChatFailure::Route(route)
}
