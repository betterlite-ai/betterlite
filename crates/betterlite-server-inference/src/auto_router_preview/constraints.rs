use super::{Error, Settings, TierParam};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Kind {
    Value,
    ShortId,
    Missing,
    Empty,
    Extra,
    Positive,
    Minimum,
    Maximum,
}

const CAP: &str = "capability_classifier_config";
const CAL: &str = "capability_classifier_config.calibration";
type Issues = Vec<(String, Kind)>;

pub(super) fn validate(config: &Settings) -> Result<(), Error> {
    let mut issues = Vec::new();
    if let Some(TierParam::Object(row)) = config.get(CAP) {
        let tiers = ["efficient_tier", "capable_tier", "base_threshold"];
        fields(row, CAP, &tiers, &mut issues);
        if let Some(TierParam::Object(cal)) = row.get("calibration") {
            fields(cal, CAL, &["version", "slope", "intercept"], &mut issues);
        }
    }
    let v2 = "llm_v2_config";
    if let Some(TierParam::Object(row)) = config.get(v2) {
        fields(row, v2, &["max_quality_gap"], &mut issues);
    }
    if let Some(TierParam::List(rules)) = config.get("keyword_tier_rules") {
        for (index, rule) in rules.iter().enumerate() {
            if let TierParam::Object(row) = rule {
                let path = format!("keyword_tier_rules.{index}");
                fields(row, &path, &["keywords", "tier"], &mut issues);
            }
        }
    }
    fields(config, "", &[], &mut issues);
    issues.is_empty().then_some(()).ok_or(Error::Fields(issues))
}

fn fields(row: &Settings, prefix: &str, required: &[&str], issues: &mut Issues) {
    for key in required.iter().filter(|name| !row.contains_key(**name)) {
        issues.push((format!("{prefix}.{key}"), Kind::Missing));
    }
    for (field, value) in row {
        let key = field.as_str();
        let options = matches!(key, "threshold_step" | "max_output_tokens");
        let format = matches!(key, "calibration" | "response_format");
        let closed = prefix == CAL || prefix == CAP && !options && !format;
        let mut add = |kind| issues.push((format!("{prefix}.{key}"), kind));
        if closed && !required.contains(&key) {
            add(Kind::Extra);
        } else if key == "keywords" && matches!(value, TierParam::List(words) if words.is_empty()) {
            add(Kind::Empty);
        } else if let TierParam::Number(raw) = value
            && let Some(num) = raw.as_f64()
            && let Some(failed) = bound(prefix, key, num)
        {
            add(failed);
        }
    }
}

fn bound(prefix: &str, key: &str, num: f64) -> Option<Kind> {
    let (low, high) = match (prefix, key) {
        ("", "context_window_escalation_buffer") if num <= 0.0 => return Some(Kind::Positive),
        (
            "",
            "match_threshold"
            | "heuristic_v2_success_threshold"
            | "hybrid_boundary_margin"
            | "context_window_escalation_buffer",
        )
        | (CAP, "base_threshold")
        | ("llm_v2_config", "max_quality_gap") => (0.0, 1.0),
        (CAL, "slope") => (0.0, 20.0),
        (CAL, "intercept") => (-20.0, 20.0),
        (CAP, "threshold_step") => (0.0, f64::MAX),
        (CAP | "llm_v2_config", "max_output_tokens") => (1.0, f64::MAX),
        _ => return None,
    };
    let lower = (num < low).then_some(Kind::Minimum);
    lower.or((num > high).then_some(Kind::Maximum))
}
