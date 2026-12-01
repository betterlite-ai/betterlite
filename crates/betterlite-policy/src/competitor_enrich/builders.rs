use indexmap::IndexMap;
use serde::Serialize;

use crate::template_catalog::TemplateRecord;

use super::error::EnrichmentError;

const RECOMMENDATION_PREFIXES: [&str; 4] = ["try", "use", "switch to", "consider"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedWord {
    pub keyword: String,
    pub action: BlockedAction,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum BlockedAction {
    #[serde(rename = "BLOCK")]
    Block,
}

fn blocked_word(keyword: String, description: String) -> BlockedWord {
    BlockedWord {
        keyword,
        action: BlockedAction::Block,
        description,
    }
}

#[must_use]
pub fn build_all_names_per_competitor(
    competitors: &[String],
    variations: &IndexMap<String, Vec<String>>,
) -> IndexMap<String, Vec<String>> {
    competitors
        .iter()
        .map(|competitor| {
            let mut names = vec![competitor.clone()];
            if let Some(extra) = variations.get(competitor) {
                names.extend(extra.iter().cloned());
            }
            (competitor.clone(), names)
        })
        .collect()
}

#[must_use]
pub fn build_name_blocked_words(
    competitors: &[String],
    all_names: &IndexMap<String, Vec<String>>,
) -> Vec<BlockedWord> {
    let mut words = Vec::new();
    for competitor in competitors {
        let Some(names) = all_names.get(competitor) else {
            continue;
        };
        for name in names {
            let description = if name == competitor {
                format!("Competitor: {competitor}")
            } else {
                format!("Competitor variation ({competitor}): {name}")
            };
            words.push(blocked_word(name.clone(), description));
        }
    }
    words
}

#[must_use]
pub fn build_recommendation_blocked_words(
    competitors: &[String],
    all_names: &IndexMap<String, Vec<String>>,
) -> Vec<BlockedWord> {
    let mut words = Vec::new();
    for competitor in competitors {
        let Some(names) = all_names.get(competitor) else {
            continue;
        };
        for name in names {
            for prefix in RECOMMENDATION_PREFIXES {
                words.push(blocked_word(
                    format!("{prefix} {name}"),
                    format!("Recommendation to competitor ({competitor})"),
                ));
            }
        }
    }
    words
}

#[must_use]
pub fn build_comparison_blocked_words(
    competitors: &[String],
    all_names: &IndexMap<String, Vec<String>>,
    brand_name: &str,
) -> Vec<BlockedWord> {
    let mut words = Vec::new();
    for competitor in competitors {
        let Some(names) = all_names.get(competitor) else {
            continue;
        };
        for name in names {
            words.push(blocked_word(
                format!("{name} is better"),
                format!("Unfavorable comparison ({competitor})"),
            ));
        }
    }
    words.push(blocked_word(
        format!("better than {brand_name}"),
        String::from("Unfavorable comparison"),
    ));
    words.push(blocked_word(
        format!("{brand_name} is worse"),
        String::from("Unfavorable comparison"),
    ));
    words
}

pub fn build_competitor_guardrail_definitions(
    definitions: &[TemplateRecord],
    competitors: &[String],
    brand_name: &str,
    variations: &IndexMap<String, Vec<String>>,
) -> Result<Vec<TemplateRecord>, EnrichmentError> {
    let all_names = build_all_names_per_competitor(competitors, variations);
    let output = serialized(&build_name_blocked_words(competitors, &all_names))?;
    let recommendation = serialized(&build_recommendation_blocked_words(competitors, &all_names))?;
    let comparison = serialized(&build_comparison_blocked_words(
        competitors,
        &all_names,
        brand_name,
    ))?;
    let mut enriched = definitions.to_vec();
    for definition in &mut enriched {
        let Some(name) = definition
            .get("guardrail_name")
            .and_then(TemplateRecord::as_str)
        else {
            continue;
        };
        let Some(words) = blocked_words_set(name, &output, &recommendation, &comparison) else {
            continue;
        };
        let Some(params) = definition
            .get_mut("litellm_params")
            .and_then(TemplateRecord::as_object_mut)
        else {
            continue;
        };
        params.insert(String::from("blocked_words"), words.clone());
    }
    Ok(enriched)
}

fn serialized(words: &[BlockedWord]) -> Result<TemplateRecord, EnrichmentError> {
    serde_json::to_value(words).map_err(|source| EnrichmentError::Serialize { source })
}

fn blocked_words_set<'words>(
    name: &str,
    output: &'words TemplateRecord,
    recommendation: &'words TemplateRecord,
    comparison: &'words TemplateRecord,
) -> Option<&'words TemplateRecord> {
    match name {
        "competitor-output-blocker"
        | "competitor-input-blocker"
        | "competitor-name-blocker"
        | "competitor-name-input-blocker"
        | "competitor-name-output-blocker" => Some(output),
        "competitor-recommendation-filter"
        | "competitor-recommendation-input-filter"
        | "competitor-recommendation-output-filter" => Some(recommendation),
        "competitor-comparison-filter"
        | "competitor-comparison-input-filter"
        | "competitor-comparison-output-filter" => Some(comparison),
        _ => None,
    }
}
