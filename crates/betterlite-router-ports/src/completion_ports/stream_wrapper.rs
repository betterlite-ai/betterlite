use super::fallbacks::AsyncWalkOptions;
use betterlite_error::error::ErrorClass;
use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ChatStreamFallback;
use betterlite_router::chat_stream_fallback::adoption::{StreamItem, Streamed};
use betterlite_router::chat_stream_fallback::error::ChatStreamFallbackError;
use betterlite_router::chat_stream_fallback::identity::StreamIdentity;
use betterlite_router::chat_stream_fallback::ports::{
    Arguments, DeploymentHold, FallbackLauncher, FallbackResponse, FallbackStream, Launch,
    PrimaryStream, StreamFailure, WrapperState, mid_stream_failure,
};
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, RouterStream, StreamTakeover,
};

use super::errors::request_model;
use super::stream_codec::{
    Chunks, MissingStream, SlotHold, chunk_to_json, parse_item, router_failure, stream_items,
};
use crate::router_source::RouterSource;

pub(super) fn wrap(
    source: &dyn RouterSource,
    runs: &Arc<dyn FallbackRuns>,
    takeover: StreamTakeover,
) -> Box<dyn RouterStream> {
    let Ok(router) = source.current() else {
        return Box::new(MissingStream {
            hidden: takeover.hidden,
            slot: takeover.slot,
        });
    };
    let plan = takeover.run;
    let arguments = Arguments {
        model_group: request_model(&plan.request).unwrap_or_default(),
        messages: takeover.messages,
        kwargs: plan.request,
        aliases: router.indexes_snapshot().aliases.clone(),
        fallbacks: plan.fallbacks,
        context_window_fallbacks: plan.context_window_fallbacks,
        content_policy_fallbacks: plan.content_policy_fallbacks,
    };
    let primary = Box::new(PrimarySource {
        items: stream_items(takeover.stream.model_response, &Context::current()),
        model: takeover.model.clone(),
        provider: takeover.provider.clone(),
        produced: String::new(),
        emitted: false,
    });
    let launcher = Box::new(AdapterLauncher {
        fallbacks: Arc::clone(runs),
        attempt: takeover.attempt,
        caller: plan.caller,
    });
    let hold = takeover
        .slot
        .map(|slot| -> Box<dyn DeploymentHold> { Box::new(SlotHold(slot)) });
    let state = WrapperState {
        model: takeover.model,
        provider: takeover.provider,
        hidden_params: takeover.hidden,
        response_headers: None,
    };
    Box::new(WrappedFallback {
        inner: ChatStreamFallback::new(primary, launcher, hold, state, arguments),
    })
}

pub(super) struct PrimarySource {
    pub(super) items: Chunks,
    pub(super) model: String,
    pub(super) provider: Option<String>,
    pub(super) produced: String,
    pub(super) emitted: bool,
}

#[async_trait]
impl PrimaryStream for PrimarySource {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        let Some(raw) = self.items.next().await else {
            return Ok(None);
        };
        let (parsed, original_status) = match raw {
            Ok(value) => (parse_item(value), None),
            Err(failed) => (Err(*failed.error), failed.original_status),
        };
        match parsed.inspect_err(remember) {
            // a non-429 4xx the provider sent raises as mapped, whatever exception_type mapped it to
            Err(error)
                if original_status
                    .is_some_and(|code| (400..500).contains(&code) && code != 429) =>
            {
                Err(StreamFailure {
                    class: error.class,
                    original: None,
                })
            }
            Ok(item) => {
                self.emitted = true;
                if let Some(choice) = item.chunk.choices.first()
                    && let Some(content) = &choice.delta.content
                {
                    self.produced.push_str(content);
                }
                Ok(Some(item))
            }
            Err(error) => Err(mid_stream_failure(
                error.class,
                self.produced.clone(),
                !self.emitted,
                &self.model,
                self.provider.as_deref(),
            )),
        }
    }

    async fn close(&mut self) {
        self.items = stream::empty().boxed();
    }
}

fn remember(error: &RouterError) {
    if let Some(resume) = Context::current().get::<Resume>() {
        let slot = &resume.0;
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.class.clone());
    }
}

// Consumed by the next fallback walk, before it dispatches any new attempts.
struct Resume(Mutex<Option<ErrorClass>>);

pub(super) fn walk_options() -> AsyncWalkOptions {
    let failure = Context::current().get::<Resume>().and_then(|pending| {
        let slot = &pending.0;
        slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    });
    AsyncWalkOptions {
        failure,
        errors: None,
    }
}

struct AdapterLauncher {
    fallbacks: Arc<dyn FallbackRuns>,
    attempt: Arc<dyn AsyncAttempt>,
    // the call's caller, which the mid-stream walk's access and budget checks decide on like the first one
    caller: Option<Arc<UserAPIKeyAuth>>,
}

#[async_trait]
impl FallbackLauncher for AdapterLauncher {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        let Launch {
            failure,
            kwargs,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            include_fallback_errors,
            disable_fallbacks,
            ..
        } = launch;
        if disable_fallbacks {
            return Err(StreamFailure {
                class: failure,
                original: walk_options().failure,
            });
        }
        let run = FallbackRun {
            request: kwargs,
            fallbacks,
            context_window_fallbacks,
            content_policy_fallbacks,
            include_fallback_errors,
            caller: self.caller.clone(),
        };
        match self
            .fallbacks
            .run(Box::new(run), Arc::clone(&self.attempt))
            .await
        {
            Ok(AsyncAnswer::Response(_)) => Ok(FallbackResponse::NonStreaming),
            Ok(AsyncAnswer::Stream(stream)) => {
                Ok(FallbackResponse::Stream(Box::new(RouterFallbackStream {
                    stream,
                })))
            }
            Err(error) => Err(router_failure(error)),
        }
    }
}

pub(super) struct RouterFallbackStream {
    pub(super) stream: Box<dyn RouterStream>,
}

#[async_trait]
impl FallbackStream for RouterFallbackStream {
    fn hidden_params(&self) -> JsonObject {
        self.stream.hidden_params()
    }

    fn response_headers(&self) -> Option<AdditionalHeaders> {
        match self.stream.hidden_params().get("additional_headers") {
            Some(Json::Object(headers)) => Some(headers.clone()),
            None
            | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                None
            }
        }
    }

    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        match self.stream.next_chunk().await {
            Ok(Some(chunk)) => parse_item(chunk).map(Some).map_err(router_failure),
            Ok(None) => Ok(None),
            Err(error) => Err(router_failure(error)),
        }
    }

    async fn close(&mut self) {
        self.stream.close().await;
    }
}

struct WrappedFallback {
    inner: ChatStreamFallback,
}

// A chunk from an adopted fallback carries that deployment's hidden params, so the first-chunk headers name it.
fn adopt(inner: &ChatStreamFallback, mut item: StreamItem) -> StreamItem {
    let identity = StreamIdentity::from(inner);
    if identity.adopted && item.hidden.is_none() {
        item.hidden = Some(identity.hidden_params.clone());
    }
    item
}

#[async_trait]
impl RouterStream for WrappedFallback {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        let context = Context::current_with_value(Resume(Mutex::new(None)));
        match self.inner.next().with_context(context).await {
            Ok(Some(Streamed::Chunk(item))) => chunk_to_json(adopt(&self.inner, *item)).map(Some),
            Ok(Some(Streamed::Empty)) => Ok(Some(Json::Null)),
            Ok(None) => Ok(None),
            Err(ChatStreamFallbackError::Raised { class }) => Err(RouterError::from(class)),
            Err(ChatStreamFallbackError::Preparation(error)) => {
                Err(RouterError::from(error.to_string()))
            }
            Err(ChatStreamFallbackError::Usage(error)) => Err(RouterError::from(error.to_string())),
        }
    }

    async fn close(&mut self) {
        self.inner.close().await;
    }

    fn hidden_params(&self) -> JsonObject {
        StreamIdentity::from(&self.inner).hidden_params.clone()
    }
}
