use crate::call_ports::errors::{fallback_error, router_from_generic};
use crate::call_ports::support::text_of;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_router::chat_stream_fallback::ports::{Launch, StreamFailure};
use betterlite_router::responses_stream_fallback::adoption::{StreamItem, Streamed};
use betterlite_router::responses_stream_fallback::ports::{
    Arguments, FallbackLauncher, FallbackResponse, FallbackStream, PrimaryStream, WrapperState,
};
use betterlite_router::responses_stream_fallback::{
    ResponsesStreamFallback, ResponsesStreamFallbackError, StreamIdentity,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, GenericStream};
use betterlite_sdk::router_call_types::ports::{Answer, Executor, Responses};
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_completion::types::FallbackRun;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks, MessagesAttempt};
use std::sync::Arc;

const CONTROLS: &str = "_mid_stream_fallback_controls";

#[derive(Clone)]
pub(super) struct ResponsesAdapter {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) generic: Arc<RouterGeneric>,
    pub(super) settings: Arc<RouterSettings>,
    pub(super) fallbacks: Arc<dyn GenericFallbacks>,
}
#[async_trait]
impl Responses for ResponsesAdapter {
    async fn responses(&self, request: GenericRequest, executor: Executor) -> Answer {
        self.generic
            .generic_call_with_fallbacks(
                &request.call_type,
                executor,
                Some(Arc::new(self.clone())),
                request.args,
            )
            .await
    }
}

#[async_trait]
impl MessagesAttempt for ResponsesAdapter {
    async fn attempt(&self, mut request: RequestMap, plain: Arc<dyn GenericAttempt>) -> Answer {
        let router = self.source.current()?;
        let controls = request.shift_remove(CONTROLS);
        if !matches!(request.get("stream"), Some(Json::Bool(true))) {
            return plain.call(request).await;
        }
        let outcome = plain.call(request.clone()).await?;
        let GenericOutcome::Stream(stream) = outcome else {
            return Ok(outcome);
        };
        if let Some(Json::Object(fields)) = controls {
            request.extend(fields.clone());
            request.insert(CONTROLS.to_owned(), Json::Object(fields));
        }
        let model_group = text_of(&request, "model").unwrap_or_default().to_owned();
        let state = WrapperState {
            model: stream.model().unwrap_or_else(|| model_group.clone()),
            hidden_params: stream.hidden_params(),
            provider: text_of(&request, "custom_llm_provider").map(str::to_owned),
        };
        let arguments = Arguments {
            model_group,
            kwargs: request,
            aliases: router.aliases.clone(),
            fallbacks: self.settings.fallbacks.clone(),
            context_window_fallbacks: self.settings.context_window_fallbacks.clone(),
            content_policy_fallbacks: self.settings.content_policy_fallbacks.clone(),
        };
        let launcher = Launcher {
            plain,
            adapter: self.clone(),
        };
        let wrapped = ResponsesStreamFallback::new(
            Box::new(Source(stream)),
            Box::new(launcher),
            state,
            arguments,
        );
        Ok(GenericOutcome::Stream(Box::new(Events(wrapped))))
    }
}

pub(super) struct Source(pub(super) Box<dyn GenericStream>);

fn failure(error: GenericError) -> StreamFailure {
    let mapped = router_from_generic(error);
    StreamFailure {
        class: mapped.class,
        original: mapped.original.map(|original| *original),
    }
}

impl Source {
    fn decode(&self, bytes: &[u8]) -> serde_json::Result<StreamItem> {
        let event = serde_json::from_slice(bytes)?;
        Ok(StreamItem {
            event,
            hidden: Some(self.0.hidden_params()),
        })
    }
}

#[async_trait]
impl PrimaryStream for Source {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        let frame = self.0.next_chunk().await.map_err(failure)?;
        convert(frame, |bytes| self.decode(&bytes)).map_err(failure)
    }
    fn collected_chunks(&self) -> Vec<Chunk> {
        self.0
            .chunks()
            .and_then(|chunks| serde_json::to_vec(&chunks).ok())
            .and_then(|wire| serde_json::from_slice(&wire).ok())
            .unwrap_or_default()
    }
    fn completed_response(&self) -> Option<ResponsesAPIStreamingResponse> {
        None
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
}
#[async_trait]
impl FallbackStream for Source {
    fn hidden_params(&self) -> HiddenParams {
        self.0.hidden_params()
    }
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure> {
        PrimaryStream::next_item(self).await
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
}

#[derive(Clone)]
pub(super) struct Launcher {
    pub(super) plain: Arc<dyn GenericAttempt>,
    pub(super) adapter: ResponsesAdapter,
}

// B310 starts with the current hop. Supply its known failure without replaying a partial response.
struct Resume {
    launcher: Launcher,
    depth: Option<Json>,
    failure: ErrorClass,
}

#[async_trait]
impl GenericAttempt for Resume {
    async fn call(&self, request: RequestMap) -> Answer {
        if request.get("fallback_depth") == self.depth.as_ref() {
            return Err(GenericError::from(self.failure.clone()));
        }
        self.launcher
            .adapter
            .attempt(request, Arc::clone(&self.launcher.plain))
            .await
    }
}

#[async_trait]
impl FallbackLauncher for Launcher {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure> {
        if launch.disable_fallbacks {
            return Err(StreamFailure {
                class: launch.failure,
                original: None,
            });
        }
        let resume = Resume {
            launcher: self.clone(),
            depth: launch.kwargs.get("fallback_depth").cloned(),
            failure: launch.failure,
        };
        let run = FallbackRun {
            request: launch.kwargs,
            fallbacks: launch.fallbacks,
            content_policy_fallbacks: launch.content_policy_fallbacks,
            context_window_fallbacks: launch.context_window_fallbacks,
            include_fallback_errors: launch.include_fallback_errors,
        };
        let outcome = self
            .adapter
            .fallbacks
            .run(Box::new(run), Arc::new(resume))
            .await
            .map_err(failure)?;
        match outcome {
            GenericOutcome::Stream(stream) => {
                Ok(FallbackResponse::Stream(Box::new(Source(stream))))
            }
            GenericOutcome::Json(body) => whole_response(body),
            GenericOutcome::Bytes(_) | GenericOutcome::Http(_) => Err(StreamFailure {
                class: plain_error("expected a responses object or stream"),
                original: None,
            }),
        }
    }
}

struct Events(ResponsesStreamFallback);
#[async_trait]
impl GenericStream for Events {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let next = self.0.next().await.map_err(|error| match error {
            ResponsesStreamFallbackError::Raised { class } => GenericError::from(class),
            ResponsesStreamFallbackError::Preparation(source) => {
                GenericError::from(fallback_error(source).class)
            }
            ResponsesStreamFallbackError::Continuation(_)
            | ResponsesStreamFallbackError::Usage(_) => {
                GenericError::from(plain_error(&error.to_string()))
            }
        })?;
        convert(next, |item| match item {
            Streamed::Event(event) => serde_json::to_vec(&event.event),
            Streamed::Response(response) => serde_json::to_vec(&response),
        })
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
    fn hidden_params(&self) -> HiddenParams {
        StreamIdentity::from(&self.0).hidden_params.clone()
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
        Some(StreamIdentity::from(&self.0).model.to_owned())
    }
}

pub(super) fn whole_response(mut body: Json) -> Result<FallbackResponse, StreamFailure> {
    let hidden_params = if let Json::Object(fields) = &mut body
        && let Some(Json::Object(hidden)) = fields.shift_remove("_hidden_params")
    {
        hidden
    } else {
        HiddenParams::new()
    };
    let wire = serde_json::to_vec(&body)
        .map_err(|error| failure(GenericError::from(plain_error(&error.to_string()))))?;
    Ok(FallbackResponse::NonStreaming {
        response: serde_json::from_slice(&wire)
            .map_err(|error| failure(GenericError::from(plain_error(&error.to_string()))))?,
        hidden_params,
    })
}

fn convert<Input, Output, Codec>(
    item: Option<Input>,
    codec: Codec,
) -> Result<Option<Output>, GenericError>
where
    Codec: FnOnce(Input) -> serde_json::Result<Output>,
{
    item.map(codec)
        .transpose()
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))
}
