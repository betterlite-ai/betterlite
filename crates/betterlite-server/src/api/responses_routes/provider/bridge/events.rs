use std::num::TryFromIntError;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use betterlite_config::api::responses_stream_primitives::loads_stream_duration_settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::estimate::{
    EstimateRequest, TokenCountRequest, UsageTokenization,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_handler::streams::AsyncResponsesEventStream;
use betterlite_core::api::responses_input_messages::{
    InputRequest, error::InputMessagesError, input_messages,
};
use betterlite_core::api::responses_stream_driver::errors::DriverError;
use betterlite_core::api::responses_stream_driver::live::{Event, LiveStream, StreamEngine};
use betterlite_core::api::responses_stream_driver::source::PayloadSource;
use betterlite_core::api::responses_stream_events::terminal::Terminal;
use betterlite_core::api::responses_stream_events::{
    BaseStreamStateInput, LoggingSnapshot, ResponsesApiBase, ResponsesEventTransform, StreamTimes,
};
use betterlite_core::cost::prepare::BillingTokenCounter as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseParams};
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::event_decode::{
    DecodedStreamResponse, transform_streaming_response,
};
use betterlite_openai::volcengine_responses::{
    error::VolcengineResponsesError, stream::transform_streaming_response as volcengine_event,
};
use betterlite_openai::xai_responses::restate_event_usage;
use betterlite_tokenizer::count::error::CountError;
use chrono::{DateTime, FixedOffset};
use futures_util::{StreamExt as _, stream::BoxStream};
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;

use super::super::Provider;
use super::{BridgedError, ResponsesBridge, callbacks::Callbacks};
use crate::spend::estimates::counter::TokenizerCounter;

pub(super) struct Events(BoxStream<'static, Result<Event, DriverError>>);

#[async_trait]
impl AsyncResponsesEventStream for Events {
    type Error = BridgedError;

    async fn next_event(&mut self) -> Option<Result<Event, BridgedError>> {
        self.0.next().await.map(|item| {
            item.map_err(|error| match error {
                DriverError::Class { class } => BridgedError::Event(class),
                DriverError::Transport(failure) => BridgedError::Transport(failure),
            })
        })
    }
}

pub(super) fn live_events(
    bridge: &ResponsesBridge,
    provider: Provider,
    logging: LoggingState,
    live: CreateLive,
) -> Result<Events, BridgedError> {
    let duration = loads_stream_duration_settings(&bridge.state.shared.environment)?;
    let details = logging.model_call_details.clone();
    let callbacks = Arc::new(Callbacks::new(bridge, &provider, logging));
    let now = callbacks.success.clock.now();
    let timing = (now, duration.max_streaming_duration_seconds);
    let limits = bridge.limits;
    let stream = async_stream::stream! {
        let hooks = callbacks.hooks(&provider);
        let name = &live.setup.custom_llm_provider;
        let transform = Transform { provider: name, callbacks: &callbacks };
        let engine = StreamEngine {
            transform: Some(&transform),
            tokenization: live.setup.request_data.as_ref().map(|_| &provider),
            calculator: Some(callbacks.as_ref()),
            hooks: &hooks,
            logging: &callbacks.logging,
            details,
            limits: &limits,
        };
        let mut driver = start(engine, &provider, &live.setup, live.source, timing);
        while let Some(item) = driver.next_event().await.transpose() {
            let failed = item.is_err();
            if let Ok(event) = &item && Terminal::of(event).is_some() {
                driver.drain_pending_logging().await;
            }
            yield item;
            if failed {
                break;
            }
        }
    };
    Ok(Events(stream.boxed()))
}

struct Transform<'call> {
    provider: &'call str,
    callbacks: &'call Callbacks,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::api::responses_routes) enum EventError {
    #[error(transparent)]
    Volcengine(#[from] VolcengineResponsesError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error("expected a Responses object")]
    Shape,
    #[error(transparent)]
    Input(#[from] InputMessagesError),
    #[error(transparent)]
    Count(#[from] CountError),
    #[error(transparent)]
    Overflow(#[from] TryFromIntError),
}

impl ResponsesEventTransform for Transform<'_> {
    type Error = EventError;

    fn transform(
        &self,
        _model: &str,
        chunk: &Json,
        _logging: &mut IndexMap<String, Json>,
    ) -> Result<Event, Self::Error> {
        let Json::Object(fields) = chunk else {
            return Err(EventError::Shape);
        };
        let mut decoded = if self.provider == "volcengine" {
            volcengine_event(fields)?
        } else {
            transform_streaming_response(fields)
        };
        if self.provider == "xai" {
            restate_event_usage(&mut decoded);
        }
        let event = match decoded {
            DecodedStreamResponse::Known { record, .. } => Event::Known(record),
            DecodedStreamResponse::Generic(record) => Event::Generic(record),
            DecodedStreamResponse::Lax { fields: lax, .. } => transcode(&lax)?,
        };
        if matches!(Terminal::of(&event), Some(Terminal::Failed)) {
            self.callbacks.failed.store(true, Ordering::Relaxed);
        }
        Ok(event)
    }
}

impl ResponsesApiBase for Provider {
    fn resolve(
        &self,
        _model: &str,
        _params: &ApiBaseParams,
    ) -> Result<Option<String>, ApiBaseError> {
        Ok(Some(self.deployment.api_base.clone()))
    }
}

fn start<'stream>(
    engine: StreamEngine<'stream, Transform<'stream>, Provider, Callbacks>,
    provider: &Provider,
    setup: &StreamSetup,
    source: Box<dyn PayloadSource>,
    (now, duration): (DateTime<FixedOffset>, Option<f64>),
) -> LiveStream<'stream, Transform<'stream>, Provider, Callbacks> {
    let empty = IndexMap::new();
    let headers = provider
        .stream_headers
        .captured
        .get()
        .map_or(&empty, |captured| &captured.headers);
    let input = BaseStreamStateInput {
        model: &setup.model,
        custom_llm_provider: Some(&setup.custom_llm_provider),
        litellm_metadata: setup.litellm_metadata.as_ref(),
        request_data: setup.request_data.as_ref(),
        call_type: setup.call_type.as_deref(),
        logging: LoggingSnapshot::read(engine.logging),
        headers,
        api_base: provider,
        times: StreamTimes {
            now,
            created_timestamp: now
                .timestamp_micros()
                .to_f64()
                .unwrap_or_default()
                .mul_add(1e-6_f64, 0.0_f64),
        },
        max_streaming_duration_seconds: duration,
    };
    LiveStream::new(engine, &input, source)
}

#[async_trait]
impl UsageTokenization for Provider {
    type Error = EventError;

    async fn messages(&self, request: &EstimateRequest<'_>) -> Result<Vec<Json>, Self::Error> {
        let input: InputRequest = transcode(request.responses_api_request)?;
        let messages = input_messages(&input, false, ApiLimits::default(), &self.tool_calls)?;
        Ok(transcode(&messages)?)
    }

    async fn count(&self, request: TokenCountRequest<'_>) -> Result<i64, Self::Error> {
        let chat = self
            .chat
            .as_ref()
            .map_err(|_error| CountError::MissingInput)?;
        let counter = TokenizerCounter {
            counter: Arc::clone(&chat.counter),
        };
        let count = if let Some(messages) = request.messages {
            counter.count_messages(request.model, messages).await?
        } else {
            counter
                .count_tokens(
                    request.model,
                    request.text,
                    None,
                    request.count_response_tokens,
                )
                .await?
        };
        Ok(i64::try_from(count)?)
    }
}
