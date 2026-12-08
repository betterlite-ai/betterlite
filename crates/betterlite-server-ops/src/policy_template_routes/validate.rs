use betterlite_policy::competitor_enrich::prompts::read_prompt;
use betterlite_policy::template_catalog::{TemplateRecord, find_local_template};

use super::error::EnrichError;
use super::request::EnrichTemplateRequest;

#[derive(Debug)]
pub struct ValidatedEnrichment {
    pub definitions: Vec<TemplateRecord>,
    pub discovery_prompt: String,
    pub brand_name: String,
}

// LiteLLM's _validate_enrichment_request, whose checks run in this order
pub fn validate_enrichment_request(
    request: &EnrichTemplateRequest,
    maximum: usize,
) -> Result<ValidatedEnrichment, EnrichError> {
    let template = find_local_template(&request.template_id)?
        .ok_or_else(|| EnrichError::not_found(&request.template_id))?;
    let Some(enrichment) = template
        .get("llm_enrichment")
        .filter(|value| !value.is_null())
    else {
        return Err(EnrichError::NotEnrichable);
    };
    if request
        .competitors
        .as_ref()
        .is_some_and(|competitors| !competitors.is_empty() && competitors.len() > maximum)
    {
        return Err(EnrichError::TooManyCompetitors { maximum });
    }
    let (parameter, prompt) = read_prompt(enrichment).map_err(EnrichError::Enrichment)?;
    // LiteLLM keeps the parameter value only when Python reads it as truthy; a non-string names the field instead
    let brand_name = request
        .parameters
        .get(parameter.as_str())
        .and_then(TemplateRecord::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| EnrichError::missing_parameter(&parameter))?;
    let discovery_prompt = prompt.replace(&format!("{{{{{parameter}}}}}"), brand_name);
    let definitions = definitions(&template)?;
    Ok(ValidatedEnrichment {
        definitions,
        discovery_prompt,
        brand_name: brand_name.to_owned(),
    })
}

pub(super) fn definitions(template: &TemplateRecord) -> Result<Vec<TemplateRecord>, EnrichError> {
    match template.get("guardrailDefinitions") {
        None => Ok(Vec::new()),
        Some(value) if value.is_null() => Ok(Vec::new()),
        Some(value) => value.as_array().cloned().ok_or_else(|| {
            EnrichError::internal("the template's guardrailDefinitions is not a list")
        }),
    }
}
