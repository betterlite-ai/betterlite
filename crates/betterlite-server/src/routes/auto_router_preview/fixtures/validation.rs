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
pub(super) const EMPTY: Case = (
    r#"{"keyword_tier_rules":[{"keywords":[],"tier":"SIMPLE"}]}"#,
    "too_short",
    r#""keyword_tier_rules",0,"keywords""#,
);
pub(super) const BUFFER: Case = (
    r#"{"context_window_escalation_buffer":0}"#,
    "greater_than",
    r#""context_window_escalation_buffer""#,
);
pub(super) const REQUIRED: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"base_threshold":0.5}}"#,
    "missing",
    r#""capability_classifier_config","efficient_tier""#,
);
pub(super) const GAP: Case = (
    r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"judge"},"llm_v2_config":{"max_quality_gap":1.1}}"#,
    "less_than_equal",
    r#""llm_v2_config","max_quality_gap""#,
);
pub(super) const TIER: Case = (
    r#"{"keyword_tier_rules":[{"keywords":["hello"]}]}"#,
    "missing",
    r#""keyword_tier_rules",0,"tier""#,
);
pub(super) const STEP: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"REASONING","base_threshold":0.5,"threshold_step":-0.1}}"#,
    "greater_than_equal",
    r#""capability_classifier_config","threshold_step""#,
);
pub(super) const TOKENS: Case = (
    r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"judge"},"llm_v2_config":{"max_quality_gap":0.5,"max_output_tokens":0}}"#,
    "greater_than_equal",
    r#""llm_v2_config","max_output_tokens""#,
);
