use std::convert::Infallible;

use axum::body::{Body, Bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_policy::competitor_enrich::constants::DEFAULT_DISCOVERY_MODEL;
use betterlite_policy::competitor_enrich::prompts::build_refinement_prompt;
use futures_util::{Stream, StreamExt as _};
use serde::Serialize;

use betterlite_server_base::keepalive_interval::PingSetting;
use betterlite_server_base::stream_chunks::frames::sse_data_frame;
use betterlite_server_management::shared_stream::call::StreamAbort;
use betterlite_server_management::shared_stream::pings::with_sse_pings;
use betterlite_server_management::shared_stream::sse::Emitted;
use betterlite_server_management::shared_stream::tail::SSE_COMMENT_PING;

use super::PolicyTemplateState;
use super::calls;
use super::enrich::{EnrichResponse, finish_events};
use super::model::{CompetitorModelClient, ModelClientError};
use super::request::EnrichTemplateRequest;
use super::validate::ValidatedEnrichment;

// _stream_competitor_events: the three modes, then the tail that sends the statuses and the done event
pub fn events<C>(
    state: PolicyTemplateState<C>,
    request: EnrichTemplateRequest,
    validated: ValidatedEnrichment,
) -> impl Stream<Item = Result<Emitted, StreamAbort>> + Send + 'static
where
    C: CompetitorModelClient + Send + Sync + 'static,
{
    async_stream::stream! {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| DEFAULT_DISCOVERY_MODEL.to_owned());
        let competitors = request.competitors.clone().unwrap_or_default();
        let instruction = request.instruction.as_deref().filter(|text| !text.is_empty());
        if let Some(refinement) = instruction
            && !competitors.is_empty()
        {
            for competitor in &competitors {
                yield Ok(event(&EnrichEvent::Competitor { name: competitor.clone() }));
            }
            let prompt = build_refinement_prompt(refinement, &competitors, &validated.brand_name);
            let streamed = calls::competitor_names(&state, &model, &prompt, competitors.clone());
            let mut rest = remaining_events(&state, &model, competitors, streamed, &validated);
            while let Some(item) = rest.next().await {
                yield item;
            }
        } else if request.competitors.as_ref().is_some_and(|list| !list.is_empty()) {
            for competitor in &competitors {
                yield Ok(event(&EnrichEvent::Competitor { name: competitor.clone() }));
            }
            let mut rest = finish_events(&state, &model, competitors, &validated);
            while let Some(item) = rest.next().await {
                yield item;
            }
        } else {
            let prompt = validated.discovery_prompt.clone();
            let streamed = calls::competitor_names(&state, &model, &prompt, Vec::new());
            let mut rest = remaining_events(&state, &model, competitors, streamed, &validated);
            while let Some(item) = rest.next().await {
                yield item;
            }
        }
    }
}

// the streamed names, then the tail; a model error sends the error event and ends the stream
fn remaining_events<'state, C, S>(
    state: &'state PolicyTemplateState<C>,
    model: &'state str,
    mut competitors: Vec<String>,
    streamed: S,
    validated: &'state ValidatedEnrichment,
) -> impl Stream<Item = Result<Emitted, StreamAbort>> + Send + Unpin + 'state
where
    C: CompetitorModelClient + 'state,
    S: Stream<Item = Result<String, ModelClientError>> + Send + 'state,
{
    async_stream::stream! {
        let mut names = Box::pin(streamed);
        while let Some(item) = names.next().await {
            match item {
                Ok(name) => {
                    competitors.push(name.clone());
                    yield Ok(event(&EnrichEvent::Competitor { name }));
                }
                Err(error) => {
                    tracing::error!("LLM competitor streaming failed: {error}");
                    yield Ok(event(&EnrichEvent::Error { message: error.to_string() }));
                    return;
                }
            }
        }
        let mut tail = finish_events(state, model, competitors, validated);
        while let Some(item) = tail.next().await {
            yield item;
        }
    }
    .boxed()
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum EnrichEvent {
    Competitor { name: String },
    Error { message: String },
    Status { message: String },
    // boxed to stay within 3x of the String variants, the limit variant_size_differences enforces
    Done(Box<EnrichResponse>),
}

pub(super) fn event(enrich_event: &EnrichEvent) -> Emitted {
    Emitted::Frame(Bytes::from(sse_data_frame(
        &serde_json::to_string(enrich_event).unwrap_or_default(),
    )))
}

#[must_use]
pub fn sse_response<S>(events: S, ping_interval: Option<&PingSetting>) -> Response
where
    S: Stream<Item = Result<Emitted, StreamAbort>> + Send + 'static,
{
    let paced = with_sse_pings(events.boxed(), ping_interval, SSE_COMMENT_PING);
    let body = paced.filter_map(|item| async move {
        match item {
            Ok(frame) => Some(Ok::<Bytes, Infallible>(frame.into_bytes())),
            Err(abort) => {
                tracing::error!(
                    "the enrich stream ended early: {} (status {})",
                    abort.detail,
                    abort.status
                );
                None
            }
        }
    });
    let mut response = Response::new(Body::from_stream(body));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}
