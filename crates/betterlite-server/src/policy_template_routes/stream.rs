use std::collections::BTreeSet;
use std::convert::Infallible;

use axum::body::{Body, Bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use betterlite_policy::competitor_enrich::builders::build_competitor_guardrail_definitions;
use betterlite_policy::competitor_enrich::clean::clean_competitor_line;
use betterlite_policy::competitor_enrich::constants::DEFAULT_COMPETITOR_DISCOVERY_MODEL;
use betterlite_policy::competitor_enrich::prompts::{
    build_discovery_prompt, build_refinement_prompt,
};
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;
use betterlite_policy::template_catalog::TemplateRecord;
use futures_util::{Stream, StreamExt as _};
use serde_json::json;

use crate::keepalive_interval::PingSetting;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::pings::with_sse_pings;
use crate::shared_stream::sse::Emitted;
use crate::shared_stream::tail::SSE_COMMENT_PING;

use super::PolicyTemplateState;
use super::calls;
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
            .unwrap_or_else(|| DEFAULT_COMPETITOR_DISCOVERY_MODEL.to_owned());
        let mut competitors = request.competitors.clone().unwrap_or_default();
        let instruction = request.instruction.as_deref().filter(|text| !text.is_empty());
        if let Some(instruction) = instruction
            && !competitors.is_empty()
        {
            for competitor in &competitors {
                yield Ok(event(competitor_event(competitor)));
            }
            let prompt = build_refinement_prompt(instruction, &competitors, &validated.brand_name);
            let existing = competitors.clone();
            let mut streamed = competitor_names(
                &state.client,
                &model,
                &prompt,
                existing,
                state.settings,
            );
            while let Some(item) = streamed.next().await {
                match item {
                    Ok(name) => {
                        competitors.push(name.clone());
                        yield Ok(event(competitor_event(&name)));
                    }
                    Err(error) => {
                        tracing::error!("LLM competitor refinement failed: {error}");
                        yield Ok(event(error_event(&error.to_string())));
                        return;
                    }
                }
            }
        } else if request.competitors.as_ref().is_some_and(|list| !list.is_empty()) {
            for competitor in &competitors {
                yield Ok(event(competitor_event(competitor)));
            }
        } else {
            let prompt = build_discovery_prompt(
                &validated.prompt,
                &validated.parameter,
                &validated.brand_name,
            );
            let mut streamed = competitor_names(&state.client, &model, &prompt, Vec::new(), state.settings);
            while let Some(item) = streamed.next().await {
                match item {
                    Ok(name) => {
                        competitors.push(name.clone());
                        yield Ok(event(competitor_event(&name)));
                    }
                    Err(error) => {
                        tracing::error!("LLM competitor streaming failed: {error}");
                        yield Ok(event(error_event(&error.to_string())));
                        return;
                    }
                }
            }
        }
        yield Ok(event(status_event(&format!(
            "Generating alternate spellings for {} competitors...",
            competitors.len()
        ))));
        let variations =
            calls::generate_variations(&state.client, &competitors, &model, state.settings).await;
        let total = variations.values().map(Vec::len).sum::<usize>();
        yield Ok(event(status_event(&format!(
            "Building guardrail definitions with {total} variations..."
        ))));
        let definitions = match build_competitor_guardrail_definitions(
            &validated.definitions,
            &competitors,
            &validated.brand_name,
            &variations,
        ) {
            Ok(definitions) => definitions,
            Err(error) => {
                tracing::error!("the enrich definitions could not be built: {error}");
                yield Ok(event(error_event(&error.to_string())));
                return;
            }
        };
        yield Ok(event(json!({
            "type": "done",
            "competitors": competitors,
            "competitor_variations": variations,
            "guardrailDefinitions": definitions,
        })));
    }
}

fn competitor_names<'state, C>(
    client: &'state C,
    model: &'state str,
    prompt: &'state str,
    existing: Vec<String>,
    settings: CompetitorSettings,
) -> impl Stream<Item = Result<String, ModelClientError>> + Send + 'state
where
    C: CompetitorModelClient + 'state,
{
    async_stream::stream! {
        let streamed = client.stream_text(model, prompt, settings.temperature).await;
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
                let line = std::mem::replace(&mut buffer, rest);
                if let Some(name) = clean_competitor_line(&line)
                    && !seen.contains(&name.to_lowercase())
                    && count < settings.max_competitor_names
                {
                    seen.insert(name.to_lowercase());
                    count = count.saturating_add(1);
                    yield Ok(name);
                }
            }
        }
        if let Some(name) = clean_competitor_line(&buffer)
            && !seen.contains(&name.to_lowercase())
            && count < settings.max_competitor_names
        {
            yield Ok(name);
        }
    }
}

fn competitor_event(name: &str) -> TemplateRecord {
    json!({"type": "competitor", "name": name})
}

fn status_event(message: &str) -> TemplateRecord {
    json!({"type": "status", "message": message})
}

fn error_event(message: &str) -> TemplateRecord {
    json!({"type": "error", "message": message})
}

fn event(value: TemplateRecord) -> Emitted {
    let mut text = String::from("data: ");
    text.push_str(&value.to_string());
    text.push_str("\n\n");
    Emitted::Frame(Bytes::from(text))
}

pub fn sse_response(
    events: impl Stream<Item = Result<Emitted, StreamAbort>> + Send + 'static,
    ping_interval: Option<PingSetting>,
) -> Response {
    let paced = with_sse_pings(events.boxed(), ping_interval.as_ref(), SSE_COMMENT_PING);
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
