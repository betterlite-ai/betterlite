use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::tools::metadata_variable_name;
use super::{MAX_TOOLS_HEADER_LENGTH, SemanticToolFilterHook};

const STATS: &str = "litellm_semantic_filter_stats";
const FILTER_TOOLS: &str = "litellm_semantic_filter_tools";
const FILTER_HEADER: &str = "x-litellm-semantic-filter";
const FILTER_TOOLS_HEADER: &str = "x-litellm-semantic-filter-tools";

impl SemanticToolFilterHook {
    #[must_use]
    pub fn response_headers(data: &JsonMap) -> BTreeMap<String, String> {
        let mut headers = BTreeMap::new();
        let Some(JsonValue::Object(metadata)) = data.get(metadata_variable_name(data)) else {
            return headers;
        };
        let Some(JsonValue::String(stats)) = metadata.get(STATS) else {
            return headers;
        };
        if stats.is_empty() {
            return headers;
        }
        headers.insert(FILTER_HEADER.to_owned(), stats.clone());
        let csv = metadata
            .get(FILTER_TOOLS)
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let safe = truncate_csv_at_name(csv, MAX_TOOLS_HEADER_LENGTH);
        if !safe.is_empty() {
            headers.insert(FILTER_TOOLS_HEADER.to_owned(), safe);
        }
        headers
    }
}

pub(super) fn truncate_csv_at_name(csv: &str, max_length: usize) -> String {
    if csv.chars().count() <= max_length {
        return csv.to_owned();
    }
    let head: String = csv
        .chars()
        .take(max_length.saturating_add(1_usize))
        .collect();
    head.rsplit_once(',')
        .map_or_else(String::new, |(before, _after)| before.to_owned())
}
