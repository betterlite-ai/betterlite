#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperError, HelperResult};
use betterlite_policy::competitor_enrich::builders::build_competitor_guardrail_definitions;
use betterlite_policy::competitor_enrich::clean::clean_competitor_line;
use betterlite_policy::competitor_enrich::prompts::build_refinement_prompt;
use betterlite_policy::competitor_enrich::variations::parse_variations_response;
use betterlite_policy::template_catalog::{TemplateRecord, find_local_template, local_templates};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    CleanLine {
        line: String,
    },
    ParseVariations {
        text: String,
        competitors: Vec<String>,
    },
    BuildDefinitions {
        template_id: String,
        competitors: Vec<String>,
        brand_name: String,
        variations: BTreeMap<String, Vec<String>>,
    },
    RefinementPrompt {
        instruction: String,
        existing_competitors: Vec<String>,
        brand_name: String,
    },
    LocalTemplateIds,
    LocalTemplate {
        template_id: String,
    },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::CleanLine { line } => Ok(json!({ "name": clean_competitor_line(line) })),
            Input::ParseVariations { text, competitors } => {
                let variations = parse_variations_response(text, competitors);
                Ok(json!({ "variations": variations }))
            }
            Input::BuildDefinitions {
                template_id,
                competitors,
                brand_name,
                variations,
            } => {
                let template = find_local_template(template_id)
                    .or_value_error()?
                    .ok_or_else(|| value_error(format!("template not found: {template_id}")))?;
                let definitions: Vec<TemplateRecord> = match template.get("guardrailDefinitions") {
                    None => Vec::new(),
                    Some(value) if value.is_null() => Vec::new(),
                    Some(value) => value.as_array().cloned().ok_or_else(|| {
                        value_error(String::from(
                            "the template's guardrailDefinitions is not a list",
                        ))
                    })?,
                };
                let variations: IndexMap<String, Vec<String>> = variations
                    .iter()
                    .map(|(name, names)| (name.clone(), names.clone()))
                    .collect();
                let enriched = build_competitor_guardrail_definitions(
                    &definitions,
                    competitors,
                    brand_name,
                    &variations,
                )
                .or_value_error()?;
                Ok(json!({ "definitions": enriched }))
            }
            Input::RefinementPrompt {
                instruction,
                existing_competitors,
                brand_name,
            } => Ok(json!({
                "prompt": build_refinement_prompt(instruction, existing_competitors, brand_name),
            })),
            Input::LocalTemplateIds => {
                let templates = local_templates().or_value_error()?;
                let ids: Vec<&str> = templates
                    .iter()
                    .filter_map(|record| record.get("id").and_then(TemplateRecord::as_str))
                    .collect();
                Ok(json!({ "ids": ids }))
            }
            Input::LocalTemplate { template_id } => Ok(json!({
                "template": find_local_template(template_id).or_value_error()?,
            })),
        }
    }
}

fn value_error(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("ValueError"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
