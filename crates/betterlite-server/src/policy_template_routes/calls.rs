use std::collections::BTreeSet;
use std::mem::replace;

use betterlite_policy::competitor_enrich::clean::clean_competitor_line;
use betterlite_policy::competitor_enrich::prompts::build_variations_prompt;
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;
use betterlite_policy::competitor_enrich::variations::parse_variations_response;
use futures_util::{Stream, StreamExt as _};
use indexmap::IndexMap;

use super::PolicyTemplateState;
use super::model::{CompetitorModelClient, ModelClientError};

// _discover_competitors_via_llm: one completion, cleaned lines, capped; a model error is an empty list
pub(super) async fn discover<C>(
    client: &C,
    prompt: &str,
    model: &str,
    settings: CompetitorSettings,
) -> Vec<String>
where
    C: CompetitorModelClient,
{
    match client.complete(model, prompt, settings.temperature).await {
        Ok(raw) => clean_discovered(&raw, settings.max_competitor_names),
        Err(error) => {
            tracing::error!("LLM competitor discovery failed: {error}");
            Vec::new()
        }
    }
}

fn clean_discovered(raw: &str, maximum: usize) -> Vec<String> {
    raw.trim()
        .split('\n')
        .filter_map(clean_competitor_line)
        .take(maximum)
        .collect()
}

// _generate_competitor_variations: the names are capped before the prompt, and a model error is an empty map
pub(super) async fn generate_variations<C>(
    client: &C,
    competitors: &[String],
    model: &str,
    settings: CompetitorSettings,
) -> IndexMap<String, Vec<String>>
where
    C: CompetitorModelClient,
{
    if competitors.is_empty() {
        return IndexMap::new();
    }
    let capped: Vec<String> = competitors
        .iter()
        .take(settings.max_competitor_names)
        .cloned()
        .collect();
    let prompt = build_variations_prompt(&capped);
    match client.complete(model, &prompt, settings.temperature).await {
        Ok(raw) => parse_variations_response(&raw, &capped),
        Err(error) => {
            tracing::error!("LLM competitor variation generation failed: {error}");
            IndexMap::new()
        }
    }
}

// _stream_llm_competitor_names: the model's deltas become cleaned, deduplicated names, capped as they arrive
pub(super) fn competitor_names<'state, C>(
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
        let mut count = existing.len();
        let mut seen: BTreeSet<String> =
            existing.into_iter().map(|name| name.to_lowercase()).collect();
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
