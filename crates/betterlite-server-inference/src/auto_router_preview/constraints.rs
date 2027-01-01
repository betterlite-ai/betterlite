use super::{Error, Settings, TierParam};

const CAP: &str = "capability_classifier_config";
const V2: &str = "llm_v2_config";

pub(super) fn validate(config: &Settings) -> Result<(), Error> {
    let tiers = ["efficient_tier", "capable_tier", "base_threshold"];
    for (name, keys) in [(CAP, tiers.as_slice()), (V2, &["max_quality_gap"])] {
        if let Some(TierParam::Object(row)) = config.get(name) {
            fields(row, name, keys)?;
        }
    }
    if let Some(TierParam::List(rules)) = config.get("keyword_tier_rules") {
        for (index, rule) in rules.iter().enumerate() {
            if let TierParam::Object(row) = rule {
                let path = format!("keyword_tier_rules.{index}");
                fields(row, &path, &["keywords", "tier"])?;
            }
        }
    }
    fields(config, "", &[])
}

fn fields(row: &Settings, prefix: &str, required: &[&str]) -> Result<(), Error> {
    if let Some(key) = required.iter().find(|name| !row.contains_key(**name)) {
        return Err(Error::Field(format!("{prefix}.{key}"), "missing"));
    }
    for (field, value) in row {
        let key = field.as_str();
        let error = |kind| Error::Field(format!("{prefix}.{key}"), kind);
        if key == "keywords" && matches!(value, TierParam::List(words) if words.is_empty()) {
            return Err(error("too_short"));
        }
        let solver = matches!(key, "threshold_step" | "max_output_tokens");
        let extra = matches!(key, "calibration" | "response_format");
        if prefix == CAP && !required.contains(&key) && !solver && !extra {
            return Err(error("extra_forbidden"));
        }
        let TierParam::Number(raw) = value else {
            continue;
        };
        let Some(num) = raw.as_f64() else {
            continue;
        };
        let ratio = ["match_threshold", "base_threshold", "max_quality_gap"].contains(&key);
        let buffer = key == "context_window_escalation_buffer";
        let kind = match key {
            _ if (buffer || ratio) && num > 1.0 => "less_than_equal",
            _ if buffer && num <= 0.0 => "greater_than",
            _ if (ratio || solver) && num < 0.0 => "greater_than_equal",
            "max_output_tokens" if num < 1.0 => "greater_than_equal",
            _ => continue,
        };
        return Err(error(kind));
    }
    Ok(())
}
