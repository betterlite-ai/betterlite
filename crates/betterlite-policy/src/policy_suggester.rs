use crate::template_catalog::TemplateRecord;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};
use thiserror::Error;

pub const DEFAULT_MODEL: &str = "gpt-4o-mini";
pub const SUGGEST_TOOL_NAME: &str = "select_policy_templates";
pub const SUGGEST_TEMPERATURE: Decimal = Decimal::from_parts(2, 0, 0, false, 1);
pub const NO_MATCH_EXPLANATION: &str = "No templates could be matched to your requirements.";

#[derive(Debug, Error)]
pub enum SuggesterError {
    #[error("invalid policy JSON: {0}")]
    Template(#[from] serde_json::Error),
    #[error("a template must be an object")]
    Record,
    #[error("the suggestion must be an object")]
    Object,
    #[error("selected_templates must be an array")]
    Array,
}

fn required_object(properties: [(&str, TemplateRecord); 2]) -> TemplateRecord {
    let required = TemplateRecord::from(properties.each_ref().map(|(name, _)| *name));
    TemplateRecord::from_iter([
        ("type", TemplateRecord::from("object")),
        ("properties", TemplateRecord::from_iter(properties)),
        ("required", required),
    ])
}

#[must_use]
pub fn suggest_tool() -> TemplateRecord {
    let string = |description: &str| {
        TemplateRecord::from_iter([("type", "string"), ("description", description)])
    };
    let selection = required_object([
        ("template_id", string("The ID of the selected template")),
        ("reason", string("Brief reason why this template matches")),
    ]);
    let list_description = "List of templates that match the user's requirements";
    let selected = TemplateRecord::from_iter([
        ("type", TemplateRecord::from("array")),
        ("items", selection),
        ("description", TemplateRecord::from(list_description)),
    ]);
    let explanation = string("Overall explanation of why these templates were suggested");
    let parameters = required_object([
        ("selected_templates", selected),
        ("explanation", explanation),
    ]);
    let description =
        "Select one or more policy templates that best match the user's security requirements";
    let function = TemplateRecord::from_iter([
        ("name", TemplateRecord::from(SUGGEST_TOOL_NAME)),
        ("description", TemplateRecord::from(description)),
        ("parameters", parameters),
    ]);
    TemplateRecord::from_iter([
        ("type", TemplateRecord::from("function")),
        ("function", function),
    ])
}

#[derive(Deserialize)]
struct Entry<'record> {
    id: &'record str,
    title: &'record str,
    description: &'record str,
    #[serde(default)]
    example_sentences: Vec<&'record str>,
}

const INTRO: &str = concat!(
    "You are a security policy advisor. The user will describe attacks or content ",
    "they want to block. Your job is to select the most relevant policy templates ",
    "from the available set. Use the select_policy_templates tool to return your ",
    "selections. Only select templates that are clearly relevant to what the user ",
    "wants to block.\n\nAvailable templates:\n\n"
);

pub fn build_system_prompt(templates: &[TemplateRecord]) -> Result<String, SuggesterError> {
    let mut entries = Vec::with_capacity(templates.len());
    for template in templates {
        if !template.is_object() {
            return Err(SuggesterError::Record);
        }
        let Entry {
            id,
            title,
            description,
            example_sentences,
        } = Entry::deserialize(template)?;
        let examples = if example_sentences.is_empty() {
            String::from("none")
        } else {
            example_sentences
                .iter()
                .map(|text| format!("\"{text}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        entries.push(format!("- ID: {id}\n  Title: {title}\n  Description: {description}\n  Example attacks it protects against: {examples}"));
    }
    Ok(format!("{INTRO}{}", entries.join("\n\n")))
}

#[must_use]
pub fn build_user_prompt(attack_examples: &[String], description: &str) -> String {
    let mut parts = Vec::new();
    let blank = |text: &str| {
        text.chars()
            .all(|ch| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'))
    };
    let examples = attack_examples.iter().filter(|example| !blank(example));
    for (number, example) in (1_usize..).zip(examples) {
        if parts.is_empty() {
            parts.push(String::from("Example attack prompts I want to block:"));
        }
        parts.push(format!("  {number}. {example}"));
    }
    if !blank(description) {
        parts.push(format!(
            "\nDescription of what I want to block: {description}"
        ));
    }
    parts.join("\n")
}

pub fn filter_selection(
    mut result: TemplateRecord,
    templates: &[TemplateRecord],
) -> Result<TemplateRecord, SuggesterError> {
    let fields = result.as_object_mut().ok_or(SuggesterError::Object)?;
    let selected = fields
        .entry("selected_templates")
        .or_insert_with(|| TemplateRecord::Array(Vec::new()))
        .as_array_mut()
        .ok_or(SuggesterError::Array)?;
    selected.retain(|entry| known_template(entry, templates));
    Ok(result)
}

fn known_template(entry: &TemplateRecord, templates: &[TemplateRecord]) -> bool {
    let Some(id) = entry.get("template_id").and_then(TemplateRecord::as_str) else {
        return false;
    };
    templates
        .iter()
        .any(|template| template.get("id").and_then(TemplateRecord::as_str) == Some(id))
}

// Keep the original argument fields and matching entries in wire order. TemplateRecord
// alone would sort every object, including the fields we pass through untouched.
pub fn filter_tool_arguments(
    arguments: &str,
    templates: &[TemplateRecord],
) -> Result<Box<RawValue>, SuggesterError> {
    let mut fields: IndexMap<String, Box<RawValue>> = serde_json::from_str(arguments)?;
    let mut matches = Vec::new();
    if let Some(selected) = fields.get("selected_templates") {
        let entries: Vec<&RawValue> = serde_json::from_str(selected.get())?;
        for entry in entries {
            if known_template(&serde_json::from_str(entry.get())?, templates) {
                matches.push(entry);
            }
        }
    }
    let filtered = to_raw_value(&matches)?;
    fields.insert(String::from("selected_templates"), filtered);
    Ok(to_raw_value(&fields)?)
}

mod tests;
