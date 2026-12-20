use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::{HeaderValue, header::CONTENT_TYPE};
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_chat_dispatch::input::StreamStamps;
use futures_util::StreamExt as _;
use futures_util::future::{BoxFuture, Either, select};

use super::responses::{Capture, convert};
use crate::api::anthropic_messages_routes::errors::answer::sse_wrap_failure;
use crate::first_byte_sse::{ProducedResponse, StreamedResponse, open_sse_before_first_byte};
use crate::keepalive_interval::PingSetting;
use crate::state::ServerState;

// Bind the deployment ID inside the first-byte relay, before it drops late headers.
pub(crate) struct Dispatch {
    pub(crate) server: Arc<ServerState>,
    pub(crate) interval: Option<PingSetting>,
}

impl Dispatch {
    pub(crate) fn new(state: &Arc<ServerState>) -> Self {
        let settings = &state.config.sections.assistant_keepalive;
        // ast-grep-ignore: no-long-names - the shared config field retains its wire name
        let configured = settings.sse_keepalive_ping_interval_seconds.as_ref();
        let mut groups = BTreeSet::new();
        let deployments = &state.executor.deployments;
        let interval = configured
            .filter(|_| {
                deployments
                    .iter()
                    .any(|row| !groups.insert(&row.model_group))
            })
            .cloned();
        if interval.is_none() {
            return Self {
                server: Arc::clone(state),
                interval: None,
            };
        }
        let mut dispatch = ServerState::new(
            &state.config,
            Arc::clone(&state.executor),
            Arc::clone(&state.shared),
        );
        dispatch.config.sections.assistant_keepalive = Settings::default();
        dispatch.subscription_runtime = Arc::clone(&state.subscription_runtime);
        dispatch.responses_polling = Arc::clone(&state.responses_polling);
        Self {
            server: Arc::new(dispatch),
            interval,
        }
    }

    pub(crate) async fn respond(
        &self,
        execution: BoxFuture<'static, Response>,
        capture: &Arc<Capture>,
        stamps: StreamStamps,
        limits: ApiLimits,
    ) -> Response {
        let server = Arc::clone(&self.server);
        let context = Arc::clone(capture);
        let answer =
            Box::pin(
                async move { convert(execution.await, &context, &server, stamps, limits).await },
            );
        let Some(interval) = self.interval.clone() else {
            return answer.await;
        };
        // Admission can fail before pre-call determines whether to start the stream timer.
        let pending = match select(answer, Box::pin(capture.admitted.notified())).await {
            Either::Left((ready, _)) => return ready,
            Either::Right(((), pending)) => pending,
        };
        let Some(call) = capture
            .call
            .get()
            .filter(|call| call.seed.stream == Some(true))
        else {
            return pending.await;
        };
        let produced = async move { Ok(produce(pending.await)) };
        let mut response =
            open_sse_before_first_byte(produced, Some(interval), "text/event-stream", None)
                .await
                .unwrap_or_else(|error| sse_wrap_failure(&error));
        if let Ok(value) = HeaderValue::from_str(&call.seed.litellm_call_id) {
            response.headers_mut().insert("x-litellm-call-id", value);
        }
        response
    }
}

fn produce(answer: Response) -> ProducedResponse {
    let mime = answer
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if mime.is_none_or(|value| !value.starts_with("text/event-stream")) {
        return ProducedResponse::Plain(answer);
    }
    let (parts, body) = answer.into_parts();
    let mut frames = body.into_data_stream();
    let stream = async_stream::stream! {
        while let Some(frame) = frames.next().await {
            match frame {
                Ok(bytes) => yield Ok(bytes),
                Err(error) => {
                    tracing::error!(%error, "Cursor stream closed during keepalive relay");
                    break;
                }
            }
        }
    };
    ProducedResponse::Streaming(StreamedResponse {
        status: parts.status,
        headers: parts.headers,
        body: stream.boxed(),
    })
}
