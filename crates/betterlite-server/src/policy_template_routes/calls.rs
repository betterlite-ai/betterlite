use betterlite_policy::competitor_enrich::clean::clean_competitor_line;
use betterlite_policy::competitor_enrich::prompts::build_variations_prompt;
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;
use betterlite_policy::competitor_enrich::variations::parse_variations_response;
use indexmap::IndexMap;

use super::model::CompetitorModelClient;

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
