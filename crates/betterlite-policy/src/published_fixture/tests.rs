#![cfg(test)]
use super::{PUBLISHED, published_fixture};
#[test]
fn files_match_the_published_ids_in_order() {
    let ids = [
        "advanced-au-pii-protection",
        "baseline-pii-protection",
        "nsfw-content-filter-australia",
        "nsfw-content-filter-basic",
        "nsfw-content-filter-all-regions",
        "gdpr-eu-pii-protection",
        "eu-ai-act-article5",
        "mcp-security-unregistered-server-block",
        "airline-passenger-data-protection-uae",
        "aviation-operations-security",
        "uae-regulatory-compliance",
        "competitor-mention-detection",
        "pdpa-singapore",
        "mas-ai-risk-management",
        "claims-agent-safety",
        "canadian-pii-protection",
    ];
    let records = published_fixture().unwrap();
    let actual = records
        .iter()
        .map(|record| record["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(actual, ids);
    assert_eq!(PUBLISHED.map(|(name, _)| name), ids);
}
