pub(super) type Case = (&'static str, &'static str);
pub(super) const TTL: Case = (
    r#"{"session_affinity_ttl_seconds":0}"#,
    r#"[{"type":"greater_than","loc":["body","complexity_router_config","session_affinity_ttl_seconds"],"msg":"Input should be greater than 0"}]"#,
);
pub(super) const LOW: Case = (
    r#"{"match_threshold":-0.1}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","match_threshold"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const HIGH: Case = (
    r#"{"match_threshold":1.5}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","match_threshold"],"msg":"Input exceeds the allowed maximum"}]"#,
);
pub(super) const COOLDOWN: Case = (
    r#"{"classifier_type":"llm","classifier_llm_config":{"model":"judge","circuit_breaker_cooldown_seconds":0}}"#,
    r#"[{"type":"greater_than","loc":["body","complexity_router_config","classifier_llm_config","circuit_breaker_cooldown_seconds"],"msg":"Input should be greater than 0"}]"#,
);
pub(super) const KEYWORD: Case = (
    r#"{"keyword_tier_rules":[{"keywords":[" "],"tier":"SIMPLE"}]}"#,
    r#"[{"type":"value_error","loc":["body","complexity_router_config","keyword_tier_rules",0],"msg":"Invalid classifier settings"}]"#,
);
pub(super) const EMPTY: Case = (
    r#"{"keyword_tier_rules":[{"keywords":[],"tier":"SIMPLE"}]}"#,
    r#"[{"type":"too_short","loc":["body","complexity_router_config","keyword_tier_rules",0,"keywords"],"msg":"List should have at least 1 item after validation, not 0"}]"#,
);
pub(super) const BUFFER: Case = (
    r#"{"context_window_escalation_buffer":0}"#,
    r#"[{"type":"greater_than","loc":["body","complexity_router_config","context_window_escalation_buffer"],"msg":"Input should be greater than 0"}]"#,
);
pub(super) const REQUIRED: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"base_threshold":0.5}}"#,
    r#"[{"type":"missing","loc":["body","complexity_router_config","capability_classifier_config","efficient_tier"],"msg":"Field required"},{"type":"missing","loc":["body","complexity_router_config","capability_classifier_config","capable_tier"],"msg":"Field required"}]"#,
);
pub(super) const GAP: Case = (
    r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"judge"},"llm_v2_config":{"max_quality_gap":1.1}}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","llm_v2_config","max_quality_gap"],"msg":"Input exceeds the allowed maximum"}]"#,
);
pub(super) const TIER: Case = (
    r#"{"keyword_tier_rules":[{"keywords":["hello"]}]}"#,
    r#"[{"type":"missing","loc":["body","complexity_router_config","keyword_tier_rules",0,"tier"],"msg":"Field required"}]"#,
);
pub(super) const STEP: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"REASONING","base_threshold":0.5,"threshold_step":-0.1}}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","capability_classifier_config","threshold_step"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const TOKENS: Case = (
    r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"judge"},"llm_v2_config":{"max_quality_gap":0.5,"max_output_tokens":0}}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","llm_v2_config","max_output_tokens"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const DUPLICATE: Case = (
    r#"{"tiers":{"SIMPLE":["a","a"]},"tier_model_configs":{"SIMPLE":[{"model_name":"a","litellm_params":{"temperature":0.1}}]}}"#,
    r#"[{"type":"value_error","loc":["body","complexity_router_config"],"msg":"Invalid classifier settings"}]"#,
);
pub(super) const EXTRA: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"v","slope":1.0,"intercept":0.0,"other":1}}}"#,
    r#"[{"type":"extra_forbidden","loc":["body","complexity_router_config","capability_classifier_config","calibration","other"],"msg":"Extra inputs are not permitted"}]"#,
);
pub(super) const SLOPE_LOW: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"v","slope":-0.1,"intercept":0.0}}}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","capability_classifier_config","calibration","slope"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const SLOPE_HIGH: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"v","slope":23.0,"intercept":0.0}}}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","capability_classifier_config","calibration","slope"],"msg":"Input exceeds the allowed maximum"}]"#,
);
pub(super) const INTERCEPT_LOW: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"v","slope":1.0,"intercept":-21.0}}}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","capability_classifier_config","calibration","intercept"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const INTERCEPT_HIGH: Case = (
    r#"{"classifier_type":"capability","classifier_llm_config":{"model":"judge"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"v","slope":1.0,"intercept":21.0}}}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","capability_classifier_config","calibration","intercept"],"msg":"Input exceeds the allowed maximum"}]"#,
);
pub(super) const HEURISTIC_LOW: Case = (
    r#"{"heuristic_v2_success_threshold":-0.1}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","heuristic_v2_success_threshold"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const HEURISTIC_HIGH: Case = (
    r#"{"heuristic_v2_success_threshold":1.5}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","heuristic_v2_success_threshold"],"msg":"Input exceeds the allowed maximum"}]"#,
);
pub(super) const HYBRID_LOW: Case = (
    r#"{"hybrid_boundary_margin":-0.1}"#,
    r#"[{"type":"greater_than_equal","loc":["body","complexity_router_config","hybrid_boundary_margin"],"msg":"Input is below the allowed minimum"}]"#,
);
pub(super) const HYBRID_HIGH: Case = (
    r#"{"hybrid_boundary_margin":1.5}"#,
    r#"[{"type":"less_than_equal","loc":["body","complexity_router_config","hybrid_boundary_margin"],"msg":"Input exceeds the allowed maximum"}]"#,
);
