use super::super::{text, transcode};
use super::{Collector, Json, JsonObject, Kind, Model, schema::Validator};
use betterlite_config::sections::{
    custom_dimensions::validate_dimension,
    llm_classifier::{ClassifierFallback, ClassifierType, ReasoningEffort, Rubric},
    tier_artifact_predictor::ArtifactSource,
};
use betterlite_router::{
    adaptive_classification::constants::DEFAULT_QUALITY_WEIGHT,
    adaptive_classification::request_type::RequestType,
    complexity_config::normalize::{MAX_EXAMPLES_CHARS, MAX_PROMPT_CHARS},
    complexity_scoring::tier::ComplexityTier,
    fuse_presets::{PresetKind, ProfileText, resolve_fuse_profile},
    preference_math::weights_total,
    tier_artifact_predictor::artifact::resolve_tier_artifact,
    two_solver_classifier::config::MAX_CALIBRATION_VERSION_LEN,
};
use std::ops::Bound;

pub(super) fn choice(validator: Validator, input: &Json) -> Option<Kind> {
    let invalid = match validator {
        Validator::ClassifierType => transcode::<_, ClassifierType>(input).is_err(),
        Validator::ClassifierFallback => transcode::<_, ClassifierFallback>(input).is_err(),
        Validator::ReasoningEffort => transcode::<_, ReasoningEffort>(input).is_err(),
        Validator::Rubric => transcode::<_, Rubric>(input).is_err(),
        Validator::RequestType => transcode::<_, RequestType>(input).is_err(),
        Validator::ArtifactSchemaVersion => {
            !matches!(input, Json::Number(version) if version.as_u64() == Some(1))
        }
    };
    let choice = matches!(validator, Validator::Rubric | Validator::RequestType);
    invalid.then_some(if choice { Kind::Choice } else { Kind::Literal })
}

pub(super) fn string(model: Model, key: &str, input: &Json) -> Option<Kind> {
    let Json::Text(value) = input else {
        return Some(Kind::Text);
    };
    match (model, key) {
        (Model::Router, "classification_prompt") => {
            length(value.trim(), MAX_PROMPT_CHARS).map(|_| Kind::Value)
        }
        (Model::Router, "classification_examples") => {
            length(value.trim(), MAX_EXAMPLES_CHARS).map(|_| Kind::Value)
        }
        (Model::Calibration, "version") => {
            let malformed = value.trim() != value || value.contains('\n');
            length(value, 128).or_else(|| malformed.then_some(Kind::Pattern))
        }
        (Model::JointCalibration, "version") => length(value.trim(), MAX_CALIBRATION_VERSION_LEN),
        (Model::Joint, "efficient_profile" | "capable_profile" | "harness") => {
            if value.trim().is_empty() {
                return Some(Kind::Short);
            }
            ProfileText::try_from(value.clone())
                .is_err()
                .then_some(Kind::Long)
        }
        (Model::Dimension, "name") => dimension_name(value),
        (Model::Router, "fallback_tier")
        | (Model::Capability, "efficient_tier" | "capable_tier")
        | (Model::Classifier, "system_prompt")
        | (Model::Jev, "instructions" | "api_key") => {
            value.trim().is_empty().then_some(Kind::Value)
        }
        (Model::Compaction, "model")
        | (Model::Jev, "deployment_name")
        | (Model::Cohort | Model::Dataset | Model::Artifact, _) => {
            value.is_empty().then_some(Kind::Short)
        }
        _ => None,
    }
}

pub(super) fn length(value: &str, max: usize) -> Option<Kind> {
    match value.chars().count() {
        0 => Some(Kind::Short),
        count if count > max => Some(Kind::Long),
        _ => None,
    }
}

fn dimension_name(value: &str) -> Option<Kind> {
    let mut letters = value.chars();
    let valid = letters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && letters.all(|letter| letter.is_ascii_alphanumeric() || letter == '_');
    length(value, 64).or_else(|| (!valid).then_some(Kind::Name))
}

pub(super) fn numeric(value: &Json, kind: Kind, low: Bound<f64>, high: Bound<f64>) -> Option<Kind> {
    let Json::Number(number) = value else {
        return Some(kind);
    };
    if kind == Kind::Integer && !number.is_i64() && !number.is_u64() {
        return Some(Kind::Fraction);
    }
    let Some(num) = number.as_f64() else {
        return Some(Kind::Finite);
    };
    match (low, high) {
        (Bound::Excluded(min), _) if num <= min => Some(Kind::Positive),
        (Bound::Included(min), _) if num < min => Some(Kind::Minimum),
        (_, Bound::Excluded(max)) if num >= max => Some(Kind::Below),
        (_, Bound::Included(max)) if num > max => Some(Kind::Maximum),
        _ => None,
    }
}

pub(super) fn invalid(model: Model, row: &JsonObject) -> bool {
    let get = |name: &str| text(row.get(name));
    match model {
        Model::Capability => {
            let step = number(row, "threshold_step").unwrap_or(0.0_f64);
            number(row, "base_threshold").is_some_and(|base| step.mul_add(2.0_f64, base) > 1.0_f64)
        }
        Model::Joint => invalid_profiles(row),
        Model::Keyword => {
            matches!(row.get("keywords"), Some(Json::List(words)) if words.iter().all(|word| matches!(word, Json::Text(raw) if raw.trim().is_empty())))
        }
        Model::Classifier => {
            get("system_prompt").is_some() && get("classification_rubric").is_some()
        }
        Model::Jev => invalid_connection(row),
        Model::Marker => invalid_marker(row),
        Model::Definition => {
            invalid_definition(get("name").unwrap_or_default(), get("description"))
        }
        Model::Dimension => {
            transcode(row).map_or(true, |input| validate_dimension(&input).is_err())
        }
        Model::Artifact => transcode(row).map_or(true, |input| {
            resolve_tier_artifact(&ArtifactSource::Inline(input)).is_err()
        }),
        Model::Global | Model::Domain | Model::Cohort => number(row, "successes")
            .zip(number(row, "observations"))
            .is_some_and(|(hits, total)| hits > total),
        Model::Router
        | Model::Calibration
        | Model::JointCalibration
        | Model::Probability
        | Model::Vision
        | Model::Entry
        | Model::Weights
        | Model::Compaction
        | Model::Dataset => false,
    }
}

fn invalid_connection(row: &JsonObject) -> bool {
    let base = text(row.get("api_base")).is_some();
    let key = text(row.get("api_key")).is_some();
    text(row.get("deployment_name"))
        .map_or(base && !key, |name| name.trim().is_empty() || base || key)
}

fn invalid_marker(row: &JsonObject) -> bool {
    let open = text(row.get("open")).unwrap_or_default().trim();
    let close = text(row.get("close")).unwrap_or_default().trim();
    open.is_empty() || close.is_empty() || open.to_lowercase() == close.to_lowercase()
}

fn invalid_definition(raw: &str, description: Option<&str>) -> bool {
    let name = raw.trim();
    let detail = description.unwrap_or_default().trim();
    name.is_empty()
        || name.chars().count() > 64
        || detail.chars().count() > 500
        || (detail.is_empty() && ComplexityTier::built_in(&name.to_uppercase()).is_none())
        || name.contains(['\n', '\r'])
        || detail.contains(['\n', '\r'])
}

fn profile(row: &JsonObject, key: &str, kind: PresetKind) -> bool {
    let Some(preset) = text(row.get(&format!("{key}_preset"))) else {
        return text(row.get(key)).is_some();
    };
    // A named preset must exist even when the caller provides custom text.
    matches!(resolve_fuse_profile(None, Some(preset), kind), Ok(Some(_)))
}

fn invalid_profiles(row: &JsonObject) -> bool {
    !profile(row, "efficient_profile", PresetKind::Model)
        || !profile(row, "capable_profile", PresetKind::Model)
        || !profile(row, "harness", PresetKind::Harness)
}

pub(super) fn weights(collector: &mut Collector, row: &JsonObject) {
    let Some(cost) = number(row, "cost").filter(|value| (0.0_f64..=1.0_f64).contains(value)) else {
        return;
    };
    let quality = number(row, "quality")
        .filter(|value| (0.0_f64..=1.0_f64).contains(value))
        .unwrap_or(DEFAULT_QUALITY_WEIGHT);
    if !weights_total(quality, cost).within_tolerance {
        collector.field("cost", Kind::Value);
    }
}

fn number(row: &JsonObject, key: &str) -> Option<f64> {
    match row.get(key) {
        Some(Json::Number(value)) => value.as_f64(),
        None | Some(_) => None,
    }
}
