use crate::template_catalog::TemplateRecord;

use super::error::EnrichmentError;

#[must_use]
pub fn build_refinement_prompt(
    instruction: &str,
    existing_competitors: &[String],
    brand_name: &str,
) -> String {
    format!(
        "I have a brand called '{brand_name}' and the following competitor list:\n{}\n\nUser instruction: {instruction}\n\nReturn ONLY the NEW names to add (not the existing ones), one per line, no numbering, no explanations. If the instruction asks to remove names, return nothing.",
        existing_competitors.join(", ")
    )
}

#[must_use]
pub fn build_variations_prompt(competitors: &[String]) -> String {
    format!(
        "For each company/brand name below, list 3-5 common misspellings, abbreviations, and alternate names that people might type. Include typos, missing spaces, wrong suffixes (e.g. 'Airlines' vs 'Airways' vs 'Airline'), and common shortcuts.\n\nNames:\n{}\n\nReturn the result as one line per variation in the format:\nOriginalName: variation1, variation2, variation3\nUse the EXACT original name before the colon. No numbering, no extra text.",
        competitors.join("\n")
    )
}

// LiteLLM reads parameter and prompt off the template's llm_enrichment object and replaces its placeholder
pub fn read_prompt(enrichment: &TemplateRecord) -> Result<(String, String), EnrichmentError> {
    let parameter = enrichment
        .get("parameter")
        .and_then(TemplateRecord::as_str)
        .ok_or(EnrichmentError::MissingParameter)?;
    let prompt = enrichment
        .get("prompt")
        .and_then(TemplateRecord::as_str)
        .ok_or(EnrichmentError::MissingPrompt)?;
    Ok((parameter.to_owned(), prompt.to_owned()))
}

#[must_use]
pub fn build_discovery_prompt(prompt: &str, parameter: &str, brand_name: &str) -> String {
    prompt.replace(&format!("{{{{{parameter}}}}}"), brand_name)
}
