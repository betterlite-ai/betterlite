#![expect(
    clippy::disallowed_types,
    reason = "a local policy template is LiteLLM's backup JSON record, which callers pass through unmodelled"
)]

use thiserror::Error;

// LiteLLM's policy_templates_backup.json keeps its records in this order, so the catalog does too
pub type TemplateRecord = serde_json::Value;

const FRAGMENTS: [(&str, &str); 18] = [
    (
        "advanced-au-pii-protection",
        include_str!("../assets/templates/local/advanced-au-pii-protection.json"),
    ),
    (
        "baseline-pii-protection",
        include_str!("../assets/templates/local/baseline-pii-protection.json"),
    ),
    (
        "nsfw-content-filter-australia",
        include_str!("../assets/templates/local/nsfw-content-filter-australia.json"),
    ),
    (
        "nsfw-content-filter-basic",
        include_str!("../assets/templates/local/nsfw-content-filter-basic.json"),
    ),
    (
        "nsfw-content-filter-all-regions",
        include_str!("../assets/templates/local/nsfw-content-filter-all-regions.json"),
    ),
    (
        "gdpr-eu-pii-protection",
        include_str!("../assets/templates/local/gdpr-eu-pii-protection.json"),
    ),
    (
        "eu-ai-act-article5",
        include_str!("../assets/templates/local/eu-ai-act-article5.json"),
    ),
    (
        "mcp-security-unregistered-server-block",
        include_str!("../assets/templates/local/mcp-security-unregistered-server-block.json"),
    ),
    (
        "airline-passenger-data-protection-uae",
        include_str!("../assets/templates/local/airline-passenger-data-protection-uae.json"),
    ),
    (
        "aviation-operations-security",
        include_str!("../assets/templates/local/aviation-operations-security.json"),
    ),
    (
        "airline-off-topic-restriction",
        include_str!("../assets/templates/local/airline-off-topic-restriction.json"),
    ),
    (
        "uae-regulatory-compliance",
        include_str!("../assets/templates/local/uae-regulatory-compliance.json"),
    ),
    (
        "competitor-mention-detection",
        include_str!("../assets/templates/local/competitor-mention-detection.json"),
    ),
    (
        "topic-filtering",
        include_str!("../assets/templates/local/topic-filtering.json"),
    ),
    (
        "prompt-injection-protection",
        include_str!("../assets/templates/local/prompt-injection-protection.json"),
    ),
    (
        "pdpa-singapore",
        include_str!("../assets/templates/local/pdpa-singapore.json"),
    ),
    (
        "mas-ai-risk-management",
        include_str!("../assets/templates/local/mas-ai-risk-management.json"),
    ),
    (
        "claims-agent-safety",
        include_str!("../assets/templates/local/claims-agent-safety.json"),
    ),
];

#[derive(Debug, Error)]
pub enum TemplateCatalogError {
    #[error("the local policy template fragment {name} is not valid JSON")]
    Fragment {
        name: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

fn decode_fragment(
    name: &'static str,
    text: &'static str,
) -> Result<TemplateRecord, TemplateCatalogError> {
    match serde_json::from_str(text) {
        Ok(record) => Ok(record),
        Err(source) => Err(TemplateCatalogError::Fragment { name, source }),
    }
}

pub fn local_templates() -> Result<Vec<TemplateRecord>, TemplateCatalogError> {
    FRAGMENTS
        .iter()
        .map(|&(name, text)| decode_fragment(name, text))
        .collect()
}

pub fn find_local_template(id: &str) -> Result<Option<TemplateRecord>, TemplateCatalogError> {
    let templates = local_templates()?;
    Ok(templates
        .into_iter()
        .find(|record| record.get("id").and_then(TemplateRecord::as_str) == Some(id)))
}

mod tests;
