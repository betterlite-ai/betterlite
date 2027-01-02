pub(super) type Case = (&'static str, &'static str);
pub(super) const INDEPENDENT_SECTIONS: Case = (
    r#"{
        "reminder_markers":[{"open":"x","close":"x"},{"open":"Y","close":" y "}],
        "session_affinity_ttl_seconds":0,
        "context_compaction":{"max_tokens":511,"trigger_ratio":1},
        "classifier_type":"jev",
        "jev_classifier_config":{"deployment_name":"d","api_key":"fixture"},
        "custom_dimensions":[{"name":"test","weight":0,"keywords":["k"]}],
        "classification_examples":" ",
        "classification_prompt":"",
        "fallback_tier":" "
    }"#,
    r#"[
        {"type":"value_error","loc":["body","complexity_router_config","fallback_tier"],"msg":"Invalid classifier settings"},
        {"type":"value_error","loc":["body","complexity_router_config","classification_prompt"],"msg":"Invalid classifier settings"},
        {"type":"value_error","loc":["body","complexity_router_config","classification_examples"],"msg":"Invalid classifier settings"},
        {"type":"greater_than","loc":["body","complexity_router_config","custom_dimensions",0,"weight"],"msg":"Input should be greater than 0"},
        {"type":"value_error","loc":["body","complexity_router_config","jev_classifier_config"],"msg":"Invalid classifier settings"},
        {"type":"less_than","loc":["body","complexity_router_config","context_compaction","ContextCompactionConfig","trigger_ratio"],"msg":"Input should be less than 1"},
        {"type":"greater_than_equal","loc":["body","complexity_router_config","context_compaction","ContextCompactionConfig","max_tokens"],"msg":"Input is below the allowed minimum"},
        {"type":"literal_error","loc":["body","complexity_router_config","context_compaction","literal[False]"],"msg":"Input is not an allowed value"},
        {"type":"greater_than","loc":["body","complexity_router_config","session_affinity_ttl_seconds"],"msg":"Input should be greater than 0"},
        {"type":"value_error","loc":["body","complexity_router_config","reminder_markers",0],"msg":"Invalid classifier settings"},
        {"type":"value_error","loc":["body","complexity_router_config","reminder_markers",1],"msg":"Invalid classifier settings"},
        {"type":"too_short","loc":["body","complexity_router_config","reminder_markers"],"msg":"List should have at least 1 item after validation, not 0"}
    ]"#,
);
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
pub(super) const INDEXED_RULES: Case = (
    r#"{"keyword_tier_rules":[{"keywords":["hello"],"tier":"SIMPLE"},{"keywords":[]},{"keywords":[" "],"tier":"MEDIUM"}],"match_threshold":2}"#,
    r#"[
        {"type":"too_short","loc":["body","complexity_router_config","keyword_tier_rules",1,"keywords"],"msg":"List should have at least 1 item after validation, not 0"},
        {"type":"missing","loc":["body","complexity_router_config","keyword_tier_rules",1,"tier"],"msg":"Field required"},
        {"type":"value_error","loc":["body","complexity_router_config","keyword_tier_rules",2],"msg":"Invalid classifier settings"},
        {"type":"less_than_equal","loc":["body","complexity_router_config","match_threshold"],"msg":"Input exceeds the allowed maximum"}
    ]"#,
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
pub(super) const MIXED: Case = (
    r#"{"session_affinity_ttl_seconds":0,"match_threshold":2,"classifier_context_per_turn_chars":0,"capability_classifier_config":{"calibration":{"slope":23,"version":"v"},"base_threshold":0.5,"efficient_tier":"SIMPLE","capable_tier":"COMPLEX"},"classifier_llm_config":{"circuit_breaker_cooldown_seconds":0}}"#,
    r#"[
        {"type":"missing","loc":["body","complexity_router_config","classifier_llm_config","model"],"msg":"Field required"},
        {"type":"greater_than","loc":["body","complexity_router_config","classifier_llm_config","circuit_breaker_cooldown_seconds"],"msg":"Input should be greater than 0"},
        {"type":"less_than_equal","loc":["body","complexity_router_config","capability_classifier_config","calibration","slope"],"msg":"Input exceeds the allowed maximum"},
        {"type":"missing","loc":["body","complexity_router_config","capability_classifier_config","calibration","intercept"],"msg":"Field required"},
        {"type":"greater_than","loc":["body","complexity_router_config","classifier_context_per_turn_chars"],"msg":"Input should be greater than 0"},
        {"type":"less_than_equal","loc":["body","complexity_router_config","match_threshold"],"msg":"Input exceeds the allowed maximum"},
        {"type":"greater_than","loc":["body","complexity_router_config","session_affinity_ttl_seconds"],"msg":"Input should be greater than 0"}
    ]"#,
);
pub(super) const KEYS: Case = (
    r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"x.y":1,"version":"v","0":1,"slope":0,"intercept":20,"[2]":1}},"keyword_tier_rules":[{"keywords":[]}]}"#,
    r#"[
        {"type":"extra_forbidden","loc":["body","complexity_router_config","capability_classifier_config","calibration","x.y"],"msg":"Extra inputs are not permitted"},
        {"type":"extra_forbidden","loc":["body","complexity_router_config","capability_classifier_config","calibration","0"],"msg":"Extra inputs are not permitted"},
        {"type":"extra_forbidden","loc":["body","complexity_router_config","capability_classifier_config","calibration","[2]"],"msg":"Extra inputs are not permitted"},
        {"type":"too_short","loc":["body","complexity_router_config","keyword_tier_rules",0,"keywords"],"msg":"List should have at least 1 item after validation, not 0"},
        {"type":"missing","loc":["body","complexity_router_config","keyword_tier_rules",0,"tier"],"msg":"Field required"}
    ]"#,
);
pub(super) const VERSION: Case = (
    r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":1,"threshold_step":0.1,"calibration":{"version":"","slope":20,"intercept":-20}}}"#,
    r#"[{"type":"string_too_short","loc":["body","complexity_router_config","capability_classifier_config","calibration","version"],"msg":"String should have at least 1 character"}]"#,
);
pub(super) const PATTERN: Case = (
    r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":" v","slope":0,"intercept":0}}}"#,
    r#"[{"type":"string_pattern_mismatch","loc":["body","complexity_router_config","capability_classifier_config","calibration","version"],"msg":"Invalid calibration version"}]"#,
);
pub(super) const RANGE: Case = (
    r#"{"session_affinity_ttl_seconds":0,"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"threshold_step":0.251}}"#,
    r#"[
        {"type":"value_error","loc":["body","complexity_router_config","capability_classifier_config"],"msg":"Invalid classifier settings"},
        {"type":"greater_than","loc":["body","complexity_router_config","session_affinity_ttl_seconds"],"msg":"Input should be greater than 0"}
    ]"#,
);
pub(super) const CALIBRATION: Case = (
    r#"{"llm_v2_config":{"calibration":{"capable":{"intercept":0,"slope":-1},"efficient":{"slope":0,"intercept":0},"prompt_version":"llm-v2-1","version":" "},"max_quality_gap":0}}"#,
    r#"[
        {"type":"string_too_short","loc":["body","complexity_router_config","llm_v2_config","calibration","version"],"msg":"String should have at least 1 character"},
        {"type":"greater_than","loc":["body","complexity_router_config","llm_v2_config","calibration","efficient","slope"],"msg":"Input should be greater than 0"},
        {"type":"greater_than","loc":["body","complexity_router_config","llm_v2_config","calibration","capable","slope"],"msg":"Input should be greater than 0"}
    ]"#,
);
pub(super) const SECTIONS: Case = (
    r#"{"reminder_markers":[{"open":"a","close":"b"},{"open":"x","close":"X"}],"session_affinity_ttl_seconds":0,"classifier_llm_config":{"vision":{"max_images":0},"model":"judge"},"llm_v2_config":{"max_quality_gap":0.5}}"#,
    r#"[
        {"type":"value_error","loc":["body","complexity_router_config","llm_v2_config"],"msg":"Invalid classifier settings"},
        {"type":"greater_than_equal","loc":["body","complexity_router_config","classifier_llm_config","vision","max_images"],"msg":"Input is below the allowed minimum"},
        {"type":"greater_than","loc":["body","complexity_router_config","session_affinity_ttl_seconds"],"msg":"Input should be greater than 0"},
        {"type":"value_error","loc":["body","complexity_router_config","reminder_markers",1],"msg":"Invalid classifier settings"}
    ]"#,
);
pub(super) const LONG: Case = (
    r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"COMPLEX","base_threshold":0.5,"calibration":{"version":"123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789","slope":1,"intercept":0}}}"#,
    r#"[{"type":"string_too_long","loc":["body","complexity_router_config","capability_classifier_config","calibration","version"],"msg":"String exceeds the allowed length"}]"#,
);
pub(super) const V2_FIELDS: Case = (
    r#"{"llm_v2_config":{"calibration":{"efficient":{"0":1,"slope":0.01},"prompt_version":"v","version":"v"},"max_quality_gap":1}}"#,
    r#"[
        {"type":"literal_error","loc":["body","complexity_router_config","llm_v2_config","calibration","prompt_version"],"msg":"Input is not an allowed value"},
        {"type":"missing","loc":["body","complexity_router_config","llm_v2_config","calibration","efficient","intercept"],"msg":"Field required"},
        {"type":"extra_forbidden","loc":["body","complexity_router_config","llm_v2_config","calibration","efficient","0"],"msg":"Extra inputs are not permitted"},
        {"type":"missing","loc":["body","complexity_router_config","llm_v2_config","calibration","capable"],"msg":"Field required"}
    ]"#,
);
