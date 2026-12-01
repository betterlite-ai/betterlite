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

pub struct BlockedWordSets {
    pub names: Vec<BlockedWord>,
    pub recommendations: Vec<BlockedWord>,
    pub comparisons: Vec<BlockedWord>,
}

const fn blocked_word(keyword: String, description: String) -> BlockedWord {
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

// LiteLLM walks competitors and their names once and builds the three blocked word lists from it
#[must_use]
pub fn blocked_word_sets(
    competitors: &[String],
    all_names: &IndexMap<String, Vec<String>>,
    brand_name: &str,
) -> BlockedWordSets {
    let mut name_words = Vec::new();
    let mut recommendation_words = Vec::new();
    let mut comparison_words = Vec::new();
    for competitor in competitors {
        let Some(all) = all_names.get(competitor) else {
            continue;
        };
        for name in all {
            let description = if name == competitor {
                format!("Competitor: {competitor}")
            } else {
                format!("Competitor variation ({competitor}): {name}")
            };
            name_words.push(blocked_word(name.clone(), description));
            for prefix in RECOMMENDATION_PREFIXES {
                recommendation_words.push(blocked_word(
                    format!("{prefix} {name}"),
                    format!("Recommendation to competitor ({competitor})"),
                ));
            }
            comparison_words.push(blocked_word(
                format!("{name} is better"),
                format!("Unfavorable comparison ({competitor})"),
            ));
        }
    }
    comparison_words.push(blocked_word(
        format!("better than {brand_name}"),
        String::from("Unfavorable comparison"),
    ));
    comparison_words.push(blocked_word(
        format!("{brand_name} is worse"),
        String::from("Unfavorable comparison"),
    ));
    BlockedWordSets {
        names: name_words,
        recommendations: recommendation_words,
        comparisons: comparison_words,
    }
}

pub fn build_guardrail_definitions(
    definitions: &[TemplateRecord],
    competitors: &[String],
    brand_name: &str,
    variations: &IndexMap<String, Vec<String>>,
) -> Result<Vec<TemplateRecord>, EnrichmentError> {
    let all_names = build_all_names_per_competitor(competitors, variations);
    let sets = blocked_word_sets(competitors, &all_names, brand_name);
    let name_words = serde_json::to_value(&sets.names)?;
    let recommendation_words = serde_json::to_value(&sets.recommendations)?;
    let comparison_words = serde_json::to_value(&sets.comparisons)?;
    let mut enriched = definitions.to_vec();
    for definition in &mut enriched {
        let Some(name) = definition
            .get("guardrail_name")
            .and_then(TemplateRecord::as_str)
        else {
            continue;
        };
        let Some(words) =
            blocked_words_set(name, &name_words, &recommendation_words, &comparison_words)
        else {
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

fn blocked_words_set<'words>(
    name: &str,
    names: &'words TemplateRecord,
    recommendations: &'words TemplateRecord,
    comparisons: &'words TemplateRecord,
) -> Option<&'words TemplateRecord> {
    match name {
        "competitor-output-blocker"
        | "competitor-input-blocker"
        | "competitor-name-blocker"
        | "competitor-name-input-blocker"
        | "competitor-name-output-blocker" => Some(names),
        "competitor-recommendation-filter"
        | "competitor-recommendation-input-filter"
        | "competitor-recommendation-output-filter" => Some(recommendations),
        "competitor-comparison-filter"
        | "competitor-comparison-input-filter"
        | "competitor-comparison-output-filter" => Some(comparisons),
        _ => None,
    }
}
