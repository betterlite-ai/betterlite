#![cfg(test)]

use super::{TemplateCatalogError, decode_fragment, find_local_template, local_templates};

const BACKUP_ORDER: [&str; 18] = [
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
    "airline-off-topic-restriction",
    "uae-regulatory-compliance",
    "competitor-mention-detection",
    "topic-filtering",
    "prompt-injection-protection",
    "pdpa-singapore",
    "mas-ai-risk-management",
    "claims-agent-safety",
];

fn ids(records: &[super::TemplateRecord]) -> Vec<String> {
    records
        .iter()
        .map(|record| {
            record
                .get("id")
                .and_then(super::TemplateRecord::as_str)
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn lookup_returns_the_eighteen_ids_in_backup_order() {
    let records = local_templates().unwrap();
    assert_eq!(records.len(), BACKUP_ORDER.len());
    assert_eq!(ids(&records), BACKUP_ORDER.to_vec());
}

#[test]
fn lookup_returns_a_record_by_id() {
    let record = find_local_template("aviation-operations-security")
        .unwrap()
        .unwrap();
    assert_eq!(
        record.get("id").and_then(super::TemplateRecord::as_str),
        Some("aviation-operations-security")
    );
    assert_eq!(
        record
            .get("llm_enrichment")
            .and_then(|enrichment| enrichment.get("parameter"))
            .and_then(super::TemplateRecord::as_str),
        Some("brand_name")
    );
}

#[test]
fn lookup_returns_none_for_an_unknown_id() {
    assert!(find_local_template("no-such-template").unwrap().is_none());
}

#[test]
fn lookup_keeps_the_keys_in_file_order() {
    let record = find_local_template("advanced-au-pii-protection")
        .unwrap()
        .unwrap();
    let keys: Vec<&str> = record
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        &keys[..4],
        ["id", "title", "description", "example_sentences"]
    );
}

#[test]
fn fragment_parses_the_record_it_holds() {
    let record = decode_fragment("probe", r#"{"id":"probe","title":"Probe"}"#).unwrap();
    assert_eq!(
        record.get("id").and_then(super::TemplateRecord::as_str),
        Some("probe")
    );
}

#[test]
fn fragment_rejects_invalid_json() {
    let error = decode_fragment("broken", r#"{"id": "#).unwrap_err();
    assert!(matches!(
        error,
        TemplateCatalogError::Fragment { name: "broken", .. }
    ));
}
