use std::convert::Infallible;
use std::sync::Arc;

use crate::messages_call::cached::routed::ReplayStream;
use async_trait::async_trait;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_core::api::messages_fake_stream::MessagesFakeStream;
use betterlite_core::api::messages_native_execute::{
    error::MessagesExecuteError, seams::SearchRequest,
};
use betterlite_core::api::messages_options::requested_optional_params;
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_agentic_execution::{
    AgenticResult, LoggingView,
    dispatch::call_agentic_completion_hooks,
    executor::{
        AnthropicContinuation, CompletionCall, ContinuationExecutor, ResponsesContinuation,
    },
};
use betterlite_core::api::responses_hook_policy::safety::ApiSurface;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use serde_json::Number;
use serde_json::value::{RawValue, to_raw_value};

use super::{SdkHooks, messages::status_class, routed};

struct Follow<'a> {
    hooks: &'a SdkHooks,
    executor: &'a dyn GenericCallExecutor,
    request: &'a GenericRequest,
}

fn entry_error(error: MessagesExecuteError) -> GenericError {
    let class = if let MessagesExecuteError::Raised(value) = &error {
        value
            .status
            .and_then(|status| status_class(status, &value.message))
            .unwrap_or_else(|| plain_error(&value.message))
    } else if let MessagesExecuteError::Classified(value) = &error {
        value.as_ref().clone()
    } else {
        plain_error(&error.to_string())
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
    let original_stream = matches!(input.get("stream"), Some(Json::Bool(true)));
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
    let follow = Follow {
        hooks,
        executor,
        request: &request,
    };
    follow.dispatch(&search, original_stream).await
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
        search: &SearchRequest<'_>,
        original_stream: bool,
    ) -> Result<GenericOutcome, GenericError> {
        let args = &self.request.args;
        let log = LoggingView {
            call_id: text(args, "litellm_call_id"),
            agentic_loop_params: None,
            websearch_converted_stream: matches!(
                args.get("_websearch_interception_converted_stream"),
                Some(Json::Bool(true))
            ),
        };
        for hook in &self.hooks.search {
            let answer = hook.try_short_circuit_search(search).await;
            if let Some(body) = answer.map_err(entry_error)? {
                if original_stream || log.websearch_converted_stream {
                    let stream = MessagesFakeStream::new(&body)
                        .map_err(|error| entry_error(MessagesExecuteError::from(error)))?;
                    return Ok(events(stream));
                }
                return Ok(GenericOutcome::Json(body));
            }
        }
        let sent = self.send(args.clone(), false).await?;
        let GenericOutcome::Json(body) = sent else {
            return Ok(sent);
        };
        self.agentic(search, log, body).await
    }

    async fn agentic(
        &self,
        search: &SearchRequest<'_>,
        log: LoggingView<'_>,
        body: Json,
    ) -> Result<GenericOutcome, GenericError> {
        let response = to_raw_value(&body).map_err(|error| plain_error(&error.to_string()))?;
        let messages: Vec<FollowupMessage> =
            transcode(search.messages).map_err(|error| plain_error(&error.to_string()))?;
        let args = search.kwargs;
        let mut kwargs = args.clone();
        for field in ["model", "messages", "stream", "max_tokens"] {
            kwargs.shift_remove(field);
        }
        let options = requested_optional_params(args, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let params = transcode(&options).map_err(|error| plain_error(&error.to_string()))?;
        let call = CompletionCall {
            response: &response,
            model: search.model,
            messages: &messages,
            optional_params: &params,
            logging: Some(log),
            stream: matches!(args.get("stream"), Some(Json::Bool(true))),
            custom_llm_provider: search.provider.unwrap_or_default(),
            kwargs: &kwargs,
            api_surface: ApiSurface::AnthropicMessages,
        };
        let result = call_agentic_completion_hooks(&call, &self.hooks.agentic, self)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        match result {
            Some(AgenticResult::Stream(stream)) => Ok(events(stream)),
            Some(AgenticResult::Response(raw)) => {
                let value = serde_json::from_str(raw.get())
                    .map_err(|error| plain_error(&error.to_string()))?;
                Ok(GenericOutcome::Json(value))
            }
            None => Ok(GenericOutcome::Json(body)),
        }
    }
}

fn events(stream: MessagesFakeStream) -> GenericOutcome {
    GenericOutcome::Stream(Box::new(ReplayStream {
        replay: Events(stream),
        hidden: HiddenParams::new(),
    }))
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
impl MessagesProviderStream for Events {
    type Error = Infallible;
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.0.next())
    }
}
