use crate::template_catalog::{TemplateCatalogError, TemplateRecord};

const PUBLISHED: [(&str, &str); 16] = [
    (
        "advanced-au-pii-protection",
        include_str!("../assets/templates/published/advanced-au-pii-protection.json"),
    ),
    (
        "baseline-pii-protection",
        include_str!("../assets/templates/published/baseline-pii-protection.json"),
    ),
    (
        "nsfw-content-filter-australia",
        include_str!("../assets/templates/published/nsfw-content-filter-australia.json"),
    ),
    (
        "nsfw-content-filter-basic",
        include_str!("../assets/templates/published/nsfw-content-filter-basic.json"),
    ),
    (
        "nsfw-content-filter-all-regions",
        include_str!("../assets/templates/published/nsfw-content-filter-all-regions.json"),
    ),
    (
        "gdpr-eu-pii-protection",
        include_str!("../assets/templates/published/gdpr-eu-pii-protection.json"),
    ),
    (
        "eu-ai-act-article5",
        include_str!("../assets/templates/published/eu-ai-act-article5.json"),
    ),
    (
        "mcp-security-unregistered-server-block",
        include_str!("../assets/templates/published/mcp-security-unregistered-server-block.json"),
    ),
    (
        "airline-passenger-data-protection-uae",
        include_str!("../assets/templates/published/airline-passenger-data-protection-uae.json"),
    ),
    (
        "aviation-operations-security",
        include_str!("../assets/templates/published/aviation-operations-security.json"),
    ),
    (
        "uae-regulatory-compliance",
        include_str!("../assets/templates/published/uae-regulatory-compliance.json"),
    ),
    (
        "competitor-mention-detection",
        include_str!("../assets/templates/published/competitor-mention-detection.json"),
    ),
    (
        "pdpa-singapore",
        include_str!("../assets/templates/published/pdpa-singapore.json"),
    ),
    (
        "mas-ai-risk-management",
        include_str!("../assets/templates/published/mas-ai-risk-management.json"),
    ),
    (
        "claims-agent-safety",
        include_str!("../assets/templates/published/claims-agent-safety.json"),
    ),
    (
        "canadian-pii-protection",
        include_str!("../assets/templates/published/canadian-pii-protection.json"),
    ),
];

pub fn published_fixture() -> Result<Vec<TemplateRecord>, TemplateCatalogError> {
    PUBLISHED
        .into_iter()
        .map(|(name, fragment)| {
            serde_json::from_str(fragment)
                .map_err(|source| TemplateCatalogError::Fragment { name, source })
        })
        .collect()
}

mod tests;
