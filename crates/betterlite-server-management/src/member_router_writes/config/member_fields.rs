use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::error::MemberRouterError;
use super::invalid;
use super::rules::{Bound, number, within};

const BUILT_IN_TIERS: [&str; 5] = ["NON_REASONING", "SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];
const MAX_TIER_NAME: usize = 64;
const MAX_TIER_DESCRIPTION: usize = 500;
const EFFORT_VALUES: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
const RUBRIC_VALUES: [&str; 4] = ["legacy", "agentic", "chat", "business"];

// the base model's own field constraints for the five nested settings, in its field order
pub(super) fn validate(raw: &JsonObject) -> Result<(), MemberRouterError> {
    if let Some(value) = raw.get("tier_definitions") {
        check_list(value, "tier_definitions", check_definition)?;
    }
    if let Some(value) = raw.get("classifier_llm_config") {
        check_llm_config(value)?;
    }
    if let Some(value) = raw.get("keyword_tier_rules") {
        check_list(value, "keyword_tier_rules", check_keyword_rule)?;
    }
    if let Some(value) = raw.get("context_compaction") {
        check_compaction(value)?;
    }
    if let Some(value) = raw.get("reminder_markers") {
        if matches!(value, Json::List(items) if items.is_empty()) {
            return Err(invalid("reminder_markers"));
        }
        check_list(value, "reminder_markers", check_marker_pair)?;
    }
    Ok(())
}
fn check_list(
    value: &Json,
    field: &str,
    check: fn(&Json, usize) -> Result<(), MemberRouterError>,
) -> Result<(), MemberRouterError> {
    let Json::List(items) = value else {
        if matches!(value, Json::Null) {
            return Ok(());
        }
        return Err(invalid(field));
    };
    for (index, item) in items.iter().enumerate() {
        check(item, index)?;
    }
    Ok(())
}
#[derive(Clone, Copy)]
enum Nested {
    Classifier,
    Compaction,
}

fn check_fields(fields: &JsonObject, base: &str, config: Nested) -> Result<(), MemberRouterError> {
    for (key, inner) in fields {
        if !nested_field_ok(config, key, inner) {
            return Err(invalid(&format!("{base}.{key}")));
        }
    }
    Ok(())
}

fn nested_field_ok(config: Nested, key: &str, value: &Json) -> bool {
    if matches!(value, Json::Null) {
        return true;
    }
    match (config, key) {
        (Nested::Classifier, "reasoning_effort") => {
            matches!(value, Json::Text(text) if EFFORT_VALUES.contains(&text.as_str()))
        }
        (Nested::Classifier, "timeout_ms") => {
            within(value, &Bound::Whole(f64::NEG_INFINITY, f64::INFINITY))
        }
        (Nested::Classifier, "circuit_breaker_enabled") => matches!(value, Json::Bool(_)),
        (Nested::Classifier, "circuit_breaker_cooldown_seconds")
        | (Nested::Compaction, "timeout_seconds") => {
            number(value).is_some_and(|parsed| parsed.is_finite() && parsed > 0.0_f64)
        }
        (Nested::Classifier, "classification_rubric") => {
            matches!(value, Json::Text(text) if RUBRIC_VALUES.contains(&text.as_str()))
        }
        (Nested::Classifier, "system_prompt") => {
            matches!(value, Json::Text(text) if !text.trim().is_empty())
        }
        (Nested::Classifier, _) => true,
        (Nested::Compaction, "model") => matches!(value, Json::Text(text) if !text.is_empty()),
        (Nested::Compaction, "trigger_ratio") => number(value)
            .is_some_and(|parsed| parsed.is_finite() && parsed > 0.0_f64 && parsed < 1.0_f64),
        (Nested::Compaction, "max_tokens") => within(value, &Bound::Whole(512.0, f64::INFINITY)),
        (Nested::Compaction, _) => false,
    }
}

fn check_llm_config(value: &Json) -> Result<(), MemberRouterError> {
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null) {
            return Ok(());
        }
        return Err(invalid("classifier_llm_config"));
    };
    if !matches!(fields.get("model"), Some(Json::Text(_))) {
        return Err(invalid("classifier_llm_config.model"));
    }
    let declared = fields.get("vision");
    if declared.is_some_and(|inner| !matches!(inner, Json::Null)) {
        let Some(Json::Object(vision)) = declared else {
            return Err(invalid("classifier_llm_config.vision"));
        };
        let enabled = vision.get("enabled");
        if !matches!(enabled, None | Some(Json::Bool(_) | Json::Null)) {
            return Err(invalid("classifier_llm_config.vision.enabled"));
        }
        let images = vision.get("max_images");
        if images.is_some_and(|image| !within(image, &Bound::Whole(1.0, f64::INFINITY))) {
            return Err(invalid("classifier_llm_config.vision.max_images"));
        }
    }
    check_fields(fields, "classifier_llm_config", Nested::Classifier)?;
    if matches!(fields.get("system_prompt"), Some(Json::Text(_)))
        && matches!(fields.get("classification_rubric"), Some(Json::Text(_)))
    {
        return Err(invalid("classifier_llm_config"));
    }
    Ok(())
}

fn check_keyword_rule(value: &Json, index: usize) -> Result<(), MemberRouterError> {
    let Json::Object(fields) = value else {
        return Err(invalid(&format!("keyword_tier_rules.{index}")));
    };
    let location = format!("keyword_tier_rules.{index}.keywords");
    let Some(Json::List(items)) = fields.get("keywords") else {
        return Err(invalid(&location));
    };
    if items.is_empty() {
        return Err(invalid(&location));
    }
    let mut named = false;
    for (position, item) in items.iter().enumerate() {
        let Json::Text(text) = item else {
            return Err(invalid(&format!(
                "keyword_tier_rules.{index}.keywords.{position}"
            )));
        };
        named |= !text.trim().is_empty();
    }
    if !matches!(fields.get("tier"), Some(Json::Text(_))) {
        return Err(invalid(&format!("keyword_tier_rules.{index}.tier")));
    }
    if !named {
        return Err(invalid(&format!("keyword_tier_rules.{index}")));
    }
    Ok(())
}

fn check_marker_pair(value: &Json, index: usize) -> Result<(), MemberRouterError> {
    let Json::Object(fields) = value else {
        return Err(invalid(&format!("reminder_markers.{index}")));
    };
    let open = marker(fields.get("open"), index, "open")?;
    let close = marker(fields.get("close"), index, "close")?;
    if open.is_empty() || close.is_empty() || open == close {
        return Err(invalid(&format!("reminder_markers.{index}")));
    }
    Ok(())
}
fn marker(value: Option<&Json>, index: usize, name: &str) -> Result<String, MemberRouterError> {
    match value {
        Some(Json::Text(text)) => Ok(text.trim().to_lowercase()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(invalid(&format!("reminder_markers.{index}.{name}")))
        }
    }
}
// ContextCompactionConfig, extra=forbid: the model, the trigger ratio, the token cap and the timeout
fn check_compaction(value: &Json) -> Result<(), MemberRouterError> {
    if matches!(value, Json::Null | Json::Bool(false)) {
        return Ok(());
    }
    let Json::Object(fields) = value else {
        return Err(invalid("context_compaction"));
    };
    check_fields(fields, "context_compaction", Nested::Compaction)
}
fn check_definition(value: &Json, index: usize) -> Result<(), MemberRouterError> {
    let location = format!("tier_definitions.{index}");
    let Json::Object(fields) = value else {
        return Err(invalid(&location));
    };
    let Some(Json::Text(name)) = fields.get("name") else {
        return Err(invalid(&format!("{location}.name")));
    };
    let definition_name = name.trim();
    let description = match fields.get("description") {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text.trim()).filter(|stripped| !stripped.is_empty()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(invalid(&format!("{location}.description")));
        }
    };
    let described = description.is_none_or(|text| {
        text.chars().count() <= MAX_TIER_DESCRIPTION && !text.contains(['\n', '\r'])
    });
    if definition_name.is_empty()
        || definition_name.contains(['\n', '\r'])
        || definition_name.chars().count() > MAX_TIER_NAME
        || !described
        || (description.is_none()
            && !BUILT_IN_TIERS.contains(&definition_name.to_uppercase().as_str()))
    {
        return Err(invalid(&location));
    }
    Ok(())
}
