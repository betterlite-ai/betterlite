use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_core::api::messages_fake_stream::MessagesFakeStream;
use betterlite_core::api::messages_native_execute::{
    error::MessagesExecuteError, seams::SearchRequest,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_agentic_execution::{
    AgenticResult, LoggingView,
    dispatch::call_agentic_completion_hooks,
    executor::{
        AnthropicContinuation, CompletionCall, ContinuationExecutor, ResponsesContinuation,
    },
    fake_stream::maybe_wrap_in_fake_stream,
};
use betterlite_core::api::responses_hook_policy::safety::ApiSurface;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use serde_json::Number;
use serde_json::value::{RawValue, to_raw_value};

use super::{SdkHooks, chat::optional_params, messages::status_class, routed};

struct Follow<'a> {
    hooks: &'a SdkHooks,
    executor: &'a dyn GenericCallExecutor,
    request: &'a GenericRequest,
}

fn entry_error(error: MessagesExecuteError) -> GenericError {
    let class = match &error {
        MessagesExecuteError::Classified(value) => value.as_ref().clone(),
        MessagesExecuteError::Raised(value) => value
            .status
            .and_then(|status| status_class(status, &value.message))
            .unwrap_or_else(|| plain_error(&value.message)),
        MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. } => plain_error(&error.to_string()),
    };
    GenericError::from(FailureCause::Messages {
        class,
        error: Arc::new(error),
    })
}

pub(super) async fn invoke(
    hooks: &SdkHooks,
    executor: &dyn GenericCallExecutor,
    mut request: GenericRequest,
) -> Result<GenericOutcome, GenericError> {
    let input = &mut request.args;
    let model = text(input, "model").unwrap_or_default().to_owned();
    let Some(Json::List(items)) = input.get("messages").cloned() else {
        return executor.call(request).await;
    };
    for hook in &hooks.pre_request {
        let changed = hook.pre_request(&model, &items, input).await;
        if let Some(mut map) = changed.map_err(entry_error)? {
            map.insert("messages".to_owned(), Json::List(items.clone()));
            map.insert("model".to_owned(), Json::Text(model.clone()));
            *input = map;
        }
    }
    let args = &request.args;
    let provider = text(args, "custom_llm_provider")
        .or_else(|| model.split_once('/').map(|pair| pair.0))
        .unwrap_or("anthropic");
    let search = SearchRequest {
        model: &model,
        messages: &items,
        tools: match args.get("tools") {
            Some(Json::List(tools)) => Some(tools),
            _ => None,
        },
        provider: Some(provider),
        kwargs: args,
    };
    for hook in &hooks.search {
        let answer = hook.try_short_circuit_search(&search).await;
        if let Some(body) = answer.map_err(entry_error)? {
            return Ok(GenericOutcome::Json(body));
        }
    }
    let follow = Follow {
        hooks,
        executor,
        request: &request,
    };
    follow.dispatch(&model, provider, &items).await
}

impl Follow<'_> {
    async fn send(&self, args: RequestMap, follow: bool) -> Result<GenericOutcome, GenericError> {
        let source = self.request;
        let request = GenericRequest {
            args,
            call_type: source.call_type.clone(),
            logging: source.logging.clone(),
            caller: source.caller.as_ref().map(Arc::clone),
        };
        if !follow {
            return self.executor.call(request).await;
        }
        let next = routed::pre_called(self.hooks, request).await?;
        routed::settled(self.hooks, self.executor, next).await
    }

    async fn dispatch(
        &self,
        model: &str,
        provider: &str,
        items: &[Json],
    ) -> Result<GenericOutcome, GenericError> {
        let args = &self.request.args;
        let sent = self.send(args.clone(), false).await?;
        let GenericOutcome::Json(body) = sent else {
            return Ok(sent);
        };
        let response = to_raw_value(&body).map_err(|error| plain_error(&error.to_string()))?;
        let messages: Vec<FollowupMessage> =
            transcode(items).map_err(|error| plain_error(&error.to_string()))?;
        let mut kwargs = args.clone();
        for field in ["model", "messages", "stream", "max_tokens"] {
            kwargs.shift_remove(field);
        }
        let params = transcode(args).map_err(|error| plain_error(&error.to_string()))?;
        let log = LoggingView {
            call_id: text(args, "litellm_call_id"),
            agentic_loop_params: None,
            websearch_converted_stream: matches!(
                args.get("_websearch_interception_converted_stream"),
                Some(Json::Bool(true))
            ),
        };
        let call = CompletionCall {
            response: &response,
            model,
            messages: &messages,
            optional_params: &optional_params(&params),
            logging: Some(log),
            stream: matches!(args.get("stream"), Some(Json::Bool(true))),
            custom_llm_provider: provider,
            kwargs: &kwargs,
            api_surface: ApiSurface::AnthropicMessages,
        };
        let result = call_agentic_completion_hooks(&call, &self.hooks.agentic, self)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        finish(result, response, log)
    }
}
fn finish(
    result: Option<AgenticResult>,
    response: Box<RawValue>,
    log: LoggingView<'_>,
) -> Result<GenericOutcome, GenericError> {
    let answer = match result {
        Some(value) => value,
        None => maybe_wrap_in_fake_stream(response, Some(log), ApiSurface::AnthropicMessages)
            .map_err(|error| plain_error(&error.to_string()))?,
    };
    match answer {
        AgenticResult::Response(raw) => Ok(GenericOutcome::Json(
            serde_json::from_str(raw.get()).map_err(|error| plain_error(&error.to_string()))?,
        )),
        AgenticResult::Stream(stream) => Ok(GenericOutcome::Stream(Box::new(Events(stream)))),
    }
}

#[async_trait]
impl ContinuationExecutor for Follow<'_> {
    type Error = GenericError;
    async fn responses(
        &self,
        _call: &ResponsesContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        Err(GenericError::from(plain_error(
            "a Messages continuation requires anthropic_messages",
        )))
    }
    async fn anthropic_messages(
        &self,
        call: &AnthropicContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        let mut args = call.params.clone();
        let messages =
            transcode(&call.messages).map_err(|error| plain_error(&error.to_string()))?;
        args.insert("messages".to_owned(), messages);
        args.insert("model".to_owned(), Json::Text(call.model.clone()));
        args.insert(
            "max_tokens".to_owned(),
            Json::Number(Number::from(call.max_tokens)),
        );
        args.insert("stream".to_owned(), Json::Bool(call.stream));
        let GenericOutcome::Json(body) = self.send(args, true).await? else {
            return Err(GenericError::from(plain_error(
                "a Messages continuation expected JSON",
            )));
        };
        Ok(to_raw_value(&body).map_err(|error| plain_error(&error.to_string()))?)
    }
}

struct Events(MessagesFakeStream);

#[async_trait]
impl GenericStream for Events {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(self.0.next())
    }
    async fn close(&mut self) {}
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        None
    }
}
