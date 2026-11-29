pub mod adoption;
pub mod error;
pub mod identity;
pub mod ports;
mod state;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod usage;

mod tests;

use betterlite_error::error::ErrorClass;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::Chunk;

use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::fallback_plans::groups::fallbacks_disabled_for_request;
use crate::router_predicates::JsonMap;

use adoption::{PreparedHidden, StreamItem, Streamed, chunks_have_generated_content};
use error::ChatStreamFallbackError;
use identity::StreamIdentity;
use ports::{
    Arguments, DeploymentHold, FallbackLauncher, FallbackResponse, FallbackStream, Launch,
    PrimaryStream, StreamFailure, WrapperState, chain,
};
use state::{FallbackState, Phase};

// Router._acompletion_streaming_iterator: the first attempt's stream, repointed when a fallback takes over.
pub struct ChatStreamFallback {
    model: String,
    provider: Option<String>,
    hidden_params: JsonObject,
    base_hidden_params: Option<JsonObject>,
    response_headers: Option<AdditionalHeaders>,
    adopted: bool,
    primary: Box<dyn PrimaryStream>,
    launcher: Box<dyn FallbackLauncher>,
    slot: Option<Box<dyn DeploymentHold>>,
    history: Vec<Chunk>,
    fallback: Option<FallbackState>,
    phase: Phase,
    arguments: Arguments,
    kwargs: JsonMap,
    finished: bool,
}

impl ChatStreamFallback {
    #[must_use]
    pub fn new(
        primary: Box<dyn PrimaryStream>,
        launcher: Box<dyn FallbackLauncher>,
        slot: Option<Box<dyn DeploymentHold>>,
        state: WrapperState,
        arguments: Arguments,
    ) -> Self {
        Self {
            model: state.model,
            provider: state.provider,
            hidden_params: state.hidden_params,
            base_hidden_params: None,
            response_headers: state.response_headers,
            adopted: false,
            primary,
            launcher,
            slot,
            history: Vec::new(),
            fallback: None,
            phase: Phase::Primary,
            kwargs: arguments.kwargs.clone(),
            arguments,
            finished: false,
        }
    }

    // The identity the stream serves after any takeover, for the caller that reports it.
    #[must_use]
    pub fn identity(&self) -> StreamIdentity<'_> {
        StreamIdentity::from(self)
    }

    // CustomStreamWrapper.__anext__ over stream_with_fallbacks' generator.
    pub async fn next(&mut self) -> Result<Option<Streamed>, ChatStreamFallbackError> {
        match self.phase {
            Phase::Finished => Ok(None),
            Phase::Empty => Ok(self.end().await),
            // the first attempt's items enter the history the commit check reads
            Phase::Primary => match self.primary.next_item().await {
                Ok(Some(item)) => {
                    self.history.push(item.chunk.clone());
                    Ok(Some(Streamed::Chunk(Box::new(item))))
                }
                Ok(None) => Ok(self.end().await),
                Err(failure) => self.recover(failure).await,
            },
            Phase::Fallback => self.next_fallback().await,
        }
    }

    // The wrapper's close on client disconnect: the generator's finally, run once.
    pub async fn close(&mut self) {
        self.phase = Phase::Finished;
        self.finish().await;
    }

    // stream_with_fallbacks' MidStreamFallbackError arm: commit the stream, or start the fallback walk.
    async fn recover(
        &mut self,
        failure: StreamFailure,
    ) -> Result<Option<Streamed>, ChatStreamFallbackError> {
        let failure_class = &failure.class;
        let ErrorClass::MidStreamFallback(details) = failure_class else {
            let class = failure_class.clone();
            return Err(self.stop(ChatStreamFallbackError::Raised { class }).await);
        };
        self.close_primary().await;
        let committed = !details.is_pre_first_chunk
            && (!details.generated_content.is_empty()
                || chunks_have_generated_content(&self.history));
        if committed {
            return Err(self.raise(failure).await);
        }
        match self.prepare_launch(failure.class) {
            Ok(launch) => self.start_fallback(launch).await,
            Err(error) => Err(self.stop(error).await),
        }
    }

    // initial_kwargs' fallback request: the router's own kwargs update, then the chains the walk reads.
    fn prepare_launch(&mut self, failure: ErrorClass) -> Result<Launch, ChatStreamFallbackError> {
        let model_group = self.arguments.model_group.clone();
        self.kwargs.insert(
            "original_function".to_owned(),
            Json::Text("_acompletion".to_owned()),
        );
        self.kwargs
            .insert("messages".to_owned(), self.arguments.messages.clone());
        update_kwargs_before_fallbacks(
            &mut self.kwargs,
            &model_group,
            &self.arguments.aliases,
            metadata::router_metadata_key(Some("_acompletion")),
        )?;
        let raw_disable = matches!(self.kwargs.get("disable_fallbacks"), Some(Json::Bool(true)));
        let request_metadata = metadata::request_metadata(&self.kwargs);
        Ok(Launch {
            failure,
            kwargs: self.kwargs.clone(),
            model_group,
            fallbacks: chain(&self.kwargs, "fallbacks", &self.arguments.fallbacks),
            context_window_fallbacks: chain(
                &self.kwargs,
                "context_window_fallbacks",
                &self.arguments.context_window_fallbacks,
            ),
            content_policy_fallbacks: chain(
                &self.kwargs,
                "content_policy_fallbacks",
                &self.arguments.content_policy_fallbacks,
            ),
            include_fallback_errors: metadata::include_fallback_errors(&self.kwargs),
            disable_fallbacks: fallbacks_disabled_for_request(&request_metadata, raw_disable),
        })
    }

    // async_function_with_fallbacks_common_utils' answer: a stream to repoint at, a non-streaming None, or a failure.
    async fn start_fallback(
        &mut self,
        launch: Launch,
    ) -> Result<Option<Streamed>, ChatStreamFallbackError> {
        let response = match self.launcher.launch(launch).await {
            Ok(response) => response,
            Err(stream_failure) => return Err(self.raise(stream_failure).await),
        };
        match response {
            FallbackResponse::Stream(stream) => {
                self.install_fallback(stream);
                self.next_fallback().await
            }
            FallbackResponse::NonStreaming => {
                self.phase = Phase::Empty;
                Ok(Some(Streamed::Empty))
            }
        }
    }

    // FallbackAwareStreamWrapper adopting the stream that takes over: its hidden params, then its items.
    fn install_fallback(&mut self, stream: Box<dyn FallbackStream>) {
        let prepared = adoption::prepare(stream.hidden_params());
        self.adopt_fallback(&prepared, stream.response_headers());
        self.fallback = Some(FallbackState {
            stream,
            prepared: None,
            usage: usage::partial_usage(&self.history),
        });
        self.phase = Phase::Fallback;
    }

    // The async for over the fallback stream; every exit runs stream_with_fallbacks' finally.
    async fn next_fallback(&mut self) -> Result<Option<Streamed>, ChatStreamFallbackError> {
        let Some(mut fallback) = self.fallback.take() else {
            return Ok(self.end().await);
        };
        let outcome = fallback.stream.next_item().await;
        let result = match outcome {
            Ok(Some(item)) => self.forward_fallback_item(&mut fallback, item),
            Ok(None) => Ok(None),
            Err(stream_failure) => Err(ChatStreamFallbackError::Raised {
                class: stream_failure.original.unwrap_or(stream_failure.class),
            }),
        };
        self.fallback = Some(fallback);
        match result {
            Ok(Some(item)) => Ok(Some(item)),
            Ok(None) => Ok(self.end().await),
            Err(error) => Err(self.stop(error).await),
        }
    }

    // The first fallback item settles the fallback's identity again, then every item carries its hidden params.
    fn forward_fallback_item(
        &mut self,
        fallback: &mut FallbackState,
        mut item: StreamItem,
    ) -> Result<Option<Streamed>, ChatStreamFallbackError> {
        let prepared = fallback.prepared.clone().unwrap_or_else(|| {
            // a fallback that failed over again only repoints itself once it yields
            let repointed = adoption::prepare(fallback.stream.hidden_params());
            fallback.prepared = Some(repointed.clone());
            self.adopt_fallback(&repointed, fallback.stream.response_headers());
            repointed
        });
        adoption::apply_to_item(&mut item, &prepared);
        if let (Some(reported), Some(partial)) =
            (item.chunk.usage.as_ref(), fallback.usage.as_ref())
        {
            let combined = usage::combine(reported, partial)?;
            item.chunk.usage = Some(combined);
        }
        Ok(Some(Streamed::Chunk(Box::new(item))))
    }

    // FallbackAwareStreamWrapper.adopt_fallback_response_headers, run again before the first fallback item.
    fn adopt_fallback(
        &mut self,
        prepared: &PreparedHidden,
        response_headers: Option<AdditionalHeaders>,
    ) {
        self.response_headers = response_headers;
        if let Some((hidden, base_hidden)) = adoption::adopted(prepared) {
            self.hidden_params = hidden;
            self.base_hidden_params = Some(base_hidden);
        }
        self.adopted = true;
    }

    // close_model_response and held_slot.aclose inside the MidStreamFallbackError handler.
    async fn close_primary(&mut self) {
        self.primary.close().await;
        if let Some(slot) = self.slot.take() {
            slot.release();
        }
    }

    // stream_with_fallbacks' shielded finally: close the failed stream, the slot and the fallback stream.
    async fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.close_primary().await;
        if let Some(fallback) = self.fallback.as_mut() {
            fallback.stream.close().await;
        }
    }

    async fn end(&mut self) -> Option<Streamed> {
        self.phase = Phase::Finished;
        self.finish().await;
        None
    }

    // stream_with_fallbacks stops with the error it raises, closing whatever the finally still holds.
    async fn stop(&mut self, error: ChatStreamFallbackError) -> ChatStreamFallbackError {
        self.phase = Phase::Finished;
        self.finish().await;
        error
    }

    // A stream failure surfaces its original exception when it has one, then stops the walk.
    async fn raise(&mut self, failure: StreamFailure) -> ChatStreamFallbackError {
        self.stop(ChatStreamFallbackError::Raised {
            class: failure.original.unwrap_or(failure.class),
        })
        .await
    }
}
