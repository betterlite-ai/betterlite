use std::collections::BTreeSet;
use std::convert::Infallible;
use std::mem::replace;

use axum::body::{Body, Bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_policy::competitor_enrich::builders::build_guardrail_definitions;
use betterlite_policy::competitor_enrich::clean::clean_competitor_line;
use betterlite_policy::competitor_enrich::constants::DEFAULT_DISCOVERY_MODEL;
use betterlite_policy::competitor_enrich::prompts::build_refinement_prompt;
use futures_util::{Stream, StreamExt as _};
use serde::Serialize;

use crate::keepalive_interval::PingSetting;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::pings::with_sse_pings;
use crate::shared_stream::sse::Emitted;
use crate::shared_stream::tail::SSE_COMMENT_PING;
use crate::stream_chunks::frames::sse_data_frame;

use super::PolicyTemplateState;
use super::calls;
use super::enrich::EnrichResponse;
use super::model::{CompetitorModelClient, ModelClientError};
use super::request::EnrichTemplateRequest;
use super::validate::ValidatedEnrichment;

// _stream_competitor_events: the three modes, then the two statuses and the done event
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
        if let Some(instruction) = instruction
            && !competitors.is_empty()
        {
            for competitor in &competitors {
                yield Ok(event(&EnrichEvent::Competitor { name: competitor.clone() }));
            }
            let prompt = build_refinement_prompt(instruction, &competitors, &validated.brand_name);
            let streamed = competitor_names(&state, &model, &prompt, competitors.clone());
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
            let streamed = competitor_names(&state, &model, &prompt, Vec::new());
            let mut rest = remaining_events(&state, &model, competitors, streamed, &validated);
            while let Some(item) = rest.next().await {
                yield item;
            }
        }
    }
}

fn competitor_names<'state, C>(
    state: &'state PolicyTemplateState<C>,
    model: &'state str,
    prompt: &'state str,
    existing: Vec<String>,
) -> impl Stream<Item = Result<String, ModelClientError>> + Send + 'state
where
    C: CompetitorModelClient + 'state,
{
    async_stream::stream! {
        let maximum = state.settings.max_competitor_names;
        let streamed = state.client.stream_text(model, prompt, state.settings.temperature).await;
        let mut deltas = match streamed {
            Ok(deltas) => Box::pin(deltas),
            Err(error) => {
                yield Err(error);
                return;
            }
        };
        let mut seen: BTreeSet<String> =
            existing.iter().map(|name| name.to_lowercase()).collect();
        let mut count = existing.len();
        let mut buffer = String::new();
        while let Some(item) = deltas.next().await {
            let delta = match item {
                Ok(delta) => delta,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            buffer.push_str(&delta);
            while let Some(newline) = buffer.find('\n') {
                let rest = buffer.split_off(newline.saturating_add(1));
                let line = replace(&mut buffer, rest);
                if let Some(name) = admit(&mut seen, &mut count, &line, maximum) {
                    yield Ok(name);
                }
            }
        }
        if let Some(name) = admit(&mut seen, &mut count, &buffer, maximum) {
            yield Ok(name);
        }
    }
}

// one cleaned line becomes a name unless it repeats case-insensitively or the cap is full
fn admit(
    seen: &mut BTreeSet<String>,
    count: &mut usize,
    line: &str,
    maximum: usize,
) -> Option<String> {
    let name = clean_competitor_line(line)?;
    let key = name.to_lowercase();
    if seen.contains(&key) || *count >= maximum {
        return None;
    }
    seen.insert(key);
    *count = count.saturating_add(1);
    Some(name)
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

// the two statuses, the variations call and the done event
fn finish_events<'state, C>(
    state: &'state PolicyTemplateState<C>,
    model: &'state str,
    competitors: Vec<String>,
    validated: &'state ValidatedEnrichment,
) -> impl Stream<Item = Result<Emitted, StreamAbort>> + Send + Unpin + 'state
where
    C: CompetitorModelClient + 'state,
{
    async_stream::stream! {
        yield Ok(event(&EnrichEvent::Status {
            message: format!(
                "Generating alternate spellings for {} competitors...",
                competitors.len()
            ),
        }));
        let variations =
            calls::generate_variations(&state.client, &competitors, model, state.settings).await;
        let total = variations.values().map(Vec::len).sum::<usize>();
        yield Ok(event(&EnrichEvent::Status {
            message: format!("Building guardrail definitions with {total} variations..."),
        }));
        let definitions = match build_guardrail_definitions(
            &validated.definitions,
            &competitors,
            &validated.brand_name,
            &variations,
        ) {
            Ok(definitions) => definitions,
            Err(error) => {
                tracing::error!("the enrich definitions could not be built: {error}");
                yield Ok(event(&EnrichEvent::Error { message: error.to_string() }));
                return;
            }
        };
        yield Ok(event(&EnrichEvent::Done(Box::new(EnrichResponse {
            guardrail_definitions: definitions,
            competitors,
            competitor_variations: variations,
        }))));
    }
    .boxed()
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum EnrichEvent {
    Competitor { name: String },
    Error { message: String },
    Status { message: String },
    // boxed to stay within 3x of the String variants, the limit variant_size_differences enforces
    Done(Box<EnrichResponse>),
}

fn event(enrich_event: &EnrichEvent) -> Emitted {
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
            Ok(item) => Some(Ok::<Bytes, Infallible>(item.into_bytes())),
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
