use super::super::text;
use super::{Json, JsonObject, Kind, Model};
use betterlite_router::{
    fuse_presets::{PresetKind, ProfileText, resolve_fuse_profile},
    two_solver_classifier::config::{MAX_CALIBRATION_VERSION_LEN, PROMPT_VERSION},
};

pub(super) fn scalar(model: Model, key: &str, input: &Json) -> Option<Kind> {
    if let Json::Number(number) = input {
        return bound(model, key, number.as_f64()?);
    }
    let Json::Text(value) = input else {
        return None;
    };
    match (model, key) {
        (Model::Calibration, "version") => {
            let malformed = value.trim() != value || value.contains('\n');
            length(value, 128).or_else(|| malformed.then_some(Kind::Pattern))
        }
        (Model::JointCalibration, "version") => length(value.trim(), MAX_CALIBRATION_VERSION_LEN),
        (Model::JointCalibration, "prompt_version") => {
            (value != PROMPT_VERSION).then_some(Kind::Literal)
        }
        (Model::Joint, "efficient_profile" | "capable_profile" | "harness") => {
            if value.trim().is_empty() {
                return Some(Kind::Short);
            }
            ProfileText::try_from(value.clone())
                .is_err()
                .then_some(Kind::Long)
        }
        (Model::Capability | Model::Joint, "response_format") => {
            (!matches!(value.as_str(), "json_schema" | "json_object")).then_some(Kind::Literal)
        }
        (Model::Capability, "efficient_tier" | "capable_tier")
        | (Model::Classifier, "system_prompt")
        | (Model::Jev, "instructions" | "api_key") => {
            value.trim().is_empty().then_some(Kind::Value)
        }
        (Model::Jev, "deployment_name") => value.is_empty().then_some(Kind::Short),
        _ => None,
    }
}

fn bound(model: Model, key: &str, num: f64) -> Option<Kind> {
    let (low, high) = match key {
        "context_window_escalation_buffer" if num <= 0.0_f64 => return Some(Kind::Positive),
        "match_threshold"
        | "heuristic_v2_success_threshold"
        | "hybrid_boundary_margin"
        | "context_window_escalation_buffer"
        | "base_threshold"
        | "max_quality_gap" => (0.0_f64, 1.0_f64),
        "slope" if matches!(model, Model::Calibration) => (0.0_f64, 20.0_f64),
        "intercept" if matches!(model, Model::Calibration) => (-20.0_f64, 20.0_f64),
        "classifier_context_window_size"
        | "classifier_context_budget_chars"
        | "tier_distance_penalty"
        | "cache_aware_routing_output_tokens"
        | "threshold_step" => (0.0_f64, f64::MAX),
        "stall_escalation_repeat_threshold" => (2.0_f64, f64::MAX),
        "timeout_ms" if matches!(model, Model::Classifier) => return None,
        "max_output_tokens" | "max_images" | "timeout_ms" => (1.0_f64, f64::MAX),
        "classifier_context_per_turn_chars"
        | "stall_escalation_window"
        | "session_affinity_ttl_seconds"
        | "cache_aware_routing_timeout_ms"
        | "classifier_plugin_timeout_ms"
        | "circuit_breaker_cooldown_seconds"
        | "slope" => return (num <= 0.0_f64).then_some(Kind::Positive),
        _ => return None,
    };
    (num < low)
        .then_some(Kind::Minimum)
        .or_else(|| (num > high).then_some(Kind::Maximum))
}

pub(super) fn invalid(model: Model, row: &JsonObject) -> bool {
    match model {
        Model::Capability => {
            let number = |name: &str| match row.get(name) {
                Some(Json::Number(value)) => value.as_f64(),
                _ => None,
            };
            let step = number("threshold_step").unwrap_or(0.0_f64);
            number("base_threshold").is_some_and(|base| step.mul_add(2.0_f64, base) > 1.0_f64)
        }
        Model::Joint => {
            !profile(row, "efficient_profile", PresetKind::Model)
                || !profile(row, "capable_profile", PresetKind::Model)
                || !profile(row, "harness", PresetKind::Harness)
        }
        Model::Keyword => {
            matches!(row.get("keywords"), Some(Json::List(words)) if words.iter().all(|word| matches!(word, Json::Text(raw) if raw.trim().is_empty())))
        }
        Model::Classifier => {
            text(row.get("system_prompt")).is_some()
                && text(row.get("classification_rubric")).is_some()
        }
        Model::Router
        | Model::Calibration
        | Model::JointCalibration
        | Model::Probability
        | Model::Vision
        | Model::Jev => false,
    }
}

fn length(value: &str, max: usize) -> Option<Kind> {
    match value.chars().count() {
        0 => Some(Kind::Short),
        count if count > max => Some(Kind::Long),
        _ => None,
    }
}

fn profile(row: &JsonObject, key: &str, kind: PresetKind) -> bool {
    let Some(preset) = text(row.get(&format!("{key}_preset"))) else {
        return text(row.get(key)).is_some();
    };
    // A named preset must exist even when the caller provides custom text.
    matches!(resolve_fuse_profile(None, Some(preset), kind), Ok(Some(_)))
}
