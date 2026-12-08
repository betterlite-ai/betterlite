use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::error::MemberRouterError;
use super::invalid;
use super::rules::number;

const BUILT_IN_TIERS: [&str; 5] = ["NON_REASONING", "SIMPLE", "MEDIUM", "COMPLEX", "REASONING"];
const MAX_TIER_NAME: usize = 64;
const MAX_TIER_DESCRIPTION: usize = 500;
const MIN_COMPACTION_TOKENS: f64 = 512.0;

fn whole_at_least(value: &Json, minimum: f64) -> bool {
    number(value)
        .is_some_and(|parsed| parsed.is_finite() && parsed.fract() == 0.0 && parsed >= minimum)
}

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
        check_marker_pairs(value)?;
    }
    Ok(())
}

// a field holding a list of entries, where null is absent and every other type is the field's error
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

// ClassifierLLMConfig: the classifier model, then ClassifierVisionConfig's two fields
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
    let Some(declared) = fields.get("vision") else {
        return Ok(());
    };
    let Json::Object(vision) = declared else {
        if matches!(declared, Json::Null) {
            return Ok(());
        }
        return Err(invalid("classifier_llm_config.vision"));
    };
    if !matches!(
        vision.get("enabled"),
        None | Some(Json::Bool(_) | Json::Null)
    ) {
        return Err(invalid("classifier_llm_config.vision.enabled"));
    }
    let images = vision.get("max_images");
    if images.is_some_and(|image| !matches!(image, Json::Null) && !whole_at_least(image, 1.0)) {
        return Err(invalid("classifier_llm_config.vision.max_images"));
    }
    Ok(())
}

// KeywordTierRule: keywords that are text and at least one not blank, and a tier name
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

// ReminderMarkerPair: two delimiters that are neither blank nor equal once both are lowered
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

// ReminderMarkerPair list: the base model's min_length=1, so an empty list is the field's error
fn check_marker_pairs(value: &Json) -> Result<(), MemberRouterError> {
    if matches!(value, Json::List(items) if items.is_empty()) {
        return Err(invalid("reminder_markers"));
    }
    check_list(value, "reminder_markers", check_marker_pair)
}

// a marker is a declared string, stripped and lowered the way the pair normalizes it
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
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null | Json::Bool(false)) {
            return Ok(());
        }
        return Err(invalid("context_compaction"));
    };
    for (key, inner) in fields {
        if !compaction_field_ok(key, inner) {
            return Err(invalid(&format!("context_compaction.{key}")));
        }
    }
    Ok(())
}

fn compaction_field_ok(key: &str, value: &Json) -> bool {
    if matches!(value, Json::Null) {
        return true;
    }
    match key {
        "model" => matches!(value, Json::Text(text) if !text.is_empty()),
        "trigger_ratio" => {
            number(value).is_some_and(|parsed| parsed.is_finite() && parsed > 0.0 && parsed < 1.0)
        }
        "max_tokens" => whole_at_least(value, MIN_COMPACTION_TOKENS),
        "timeout_seconds" => number(value).is_some_and(|parsed| parsed.is_finite() && parsed > 0.0),
        _ => false,
    }
}

// TierDefinition: a name and, unless it is a built-in tier, a non-empty description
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
