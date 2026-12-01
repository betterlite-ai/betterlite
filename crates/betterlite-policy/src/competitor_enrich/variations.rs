use std::collections::BTreeMap;

use indexmap::IndexMap;

// LiteLLM matches a response line to a competitor by lowercase name, and the later spelling wins
#[must_use]
pub fn parse_variations_response(
    raw: &str,
    competitors: &[String],
) -> IndexMap<String, Vec<String>> {
    let mut canonical_by_lower: BTreeMap<String, String> = BTreeMap::new();
    for competitor in competitors {
        canonical_by_lower.insert(competitor.to_lowercase(), competitor.clone());
    }
    let mut variations: IndexMap<String, Vec<String>> = IndexMap::new();
    for line in raw.trim().split('\n') {
        let Some((name, listed)) = line.split_once(':') else {
            continue;
        };
        let Some(canonical) = canonical_by_lower.get(name.trim().to_lowercase().as_str()) else {
            continue;
        };
        let kept: Vec<String> = listed
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.to_lowercase() != canonical.to_lowercase())
            .map(str::to_owned)
            .collect();
        variations.insert(canonical.clone(), kept);
    }
    variations
}
