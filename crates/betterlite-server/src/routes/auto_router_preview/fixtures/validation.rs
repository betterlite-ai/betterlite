pub(super) type Case = (&'static str, &'static str, &'static str);

pub(super) const TTL: Case = (
    r#"{"session_affinity_ttl_seconds":0}"#,
    "greater_than",
    r#""session_affinity_ttl_seconds""#,
);
pub(super) const LOW: Case = (
    r#"{"match_threshold":-0.1}"#,
    "greater_than_equal",
    r#""match_threshold""#,
);
pub(super) const HIGH: Case = (
    r#"{"match_threshold":1.5}"#,
    "less_than_equal",
    r#""match_threshold""#,
);
pub(super) const COOLDOWN: Case = (
    r#"{"classifier_type":"llm","classifier_llm_config":{"model":"judge","circuit_breaker_cooldown_seconds":0}}"#,
    "greater_than",
    r#""classifier_llm_config","circuit_breaker_cooldown_seconds""#,
);
pub(super) const KEYWORD: Case = (
    r#"{"keyword_tier_rules":[{"keywords":[" "],"tier":"SIMPLE"}]}"#,
    "value_error",
    r#""keyword_tier_rules",0"#,
);
