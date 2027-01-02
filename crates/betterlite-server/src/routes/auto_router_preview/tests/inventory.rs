#![cfg(test)]

use super::super::{MAX_BYTES, failure, route_probe, to_bytes};
use super::{Json, rstest};
use axum::http::StatusCode;
use serde::Deserialize;

#[derive(Deserialize)]
struct Report {
    detail: Vec<Problem>,
}

#[derive(Deserialize)]
struct Problem {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<Json>,
}

fn location(suffix: &str) -> Vec<Json> {
    let mut path = vec![
        Json::Text("body".to_owned()),
        Json::Text("complexity_router_config".to_owned()),
    ];
    path.extend(suffix.split_terminator('.').map(|part| {
        part.parse::<usize>().map_or_else(
            |_| Json::Text(part.to_owned()),
            |index| Json::Number(serde_json::Number::from(index)),
        )
    }));
    path
}

fn expand(config: &str) -> String {
    let dimension = r#"{"name":"a","weight":1,"keywords":["k"]}"#;
    config
        .replace("@65", &"x".repeat(65))
        .replace("@257", &"x".repeat(257))
        .replace("@501", &"x".repeat(501))
        .replace("@513", &"x".repeat(513))
        .replace("@2001", &"x".repeat(2001))
        .replace("@4001", &"x".repeat(4001))
        .replace(r#""@invalid","#, &"false,".repeat(9000))
        .replace(r#""@limit""#, &[r#""k""#; 32].join(","))
        .replace(r#""@keywords""#, &[r#""k""#; 33].join(","))
        .replace(r#""@dimensions""#, &[dimension; 17].join(","))
        .replace(r#""@dimension_limit""#, &[dimension; 16].join(","))
}

#[rstest]
#[case::router_types(r#"{"tiers":[],"enable_non_reasoning_tier":[],"tier_definitions":{},"fallback_tier":2,"code_keywords":{},"embedding_model":false}"#, &[("dict_type", "tiers"), ("bool_type", "enable_non_reasoning_tier"), ("tuple_type", "tier_definitions"), ("string_type", "fallback_tier"), ("list_type", "code_keywords"), ("string_type", "embedding_model")])]
#[case::map_values(r#"{"tier_labels":{"bad":1},"tier_boundaries":{"a":{}},"token_thresholds":{"b":1.5},"dimension_weights":{"c":[]}}"#, &[("enum", "tier_labels.bad.[key]"), ("string_type", "tier_labels.bad"), ("float_type", "tier_boundaries.a"), ("int_from_float", "token_thresholds.b"), ("float_type", "dimension_weights.c")])]
#[case::sequence_types(r#"{"keyword_tier_rules":[{"keywords":[false],"tier":0}],"plan_mode_patterns":[2],"reminder_markers":[false]}"#, &[("string_type", "keyword_tier_rules.0.keywords.0"), ("string_type", "keyword_tier_rules.0.tier"), ("string_type", "plan_mode_patterns.0"), ("model_type", "reminder_markers.0"), ("too_short", "reminder_markers")])]
#[case::single_and_pool(r#"{"tiers":{"SIMPLE":"a","MEDIUM":["b",{"model_name":"c","litellm_params":{"temperature":1}}]}}"#, &[])]
#[case::duplicate_before_fields(r#"{"tiers":{"SIMPLE":["a","a"]},"session_affinity_ttl_seconds":0}"#, &[("value_error", "")])]
#[case::missing_name(r#"{"tiers":{"SIMPLE":[{}]}}"#, &[("missing", "model_name")])]
#[case::malformed_entry(r#"{"tiers":{"SIMPLE":42}}"#, &[("model_type", "")])]
#[case::incoming_params(r#"{"tiers":{},"tier_model_configs":{"SIMPLE":[{}]}}"#, &[("missing", "model_name")])]
#[case::model_configs(r#"{"tier_model_configs":{"SIMPLE":[{},{}]},"match_threshold":2}"#, &[("missing", "tier_model_configs.SIMPLE.0.model_name"), ("missing", "tier_model_configs.SIMPLE.1.model_name"), ("less_than_equal", "match_threshold")])]
#[case::tier_fields(r#"{"tier_definitions":[{},{"name":" "},{"name":"cheap"},{"name":"@65","description":"a"},{"name":"a","description":"@501"},{"name":"a","description":"a\nb"}]}"#, &[("missing", "tier_definitions.0.name"), ("value_error", "tier_definitions.1"), ("value_error", "tier_definitions.2"), ("value_error", "tier_definitions.3"), ("value_error", "tier_definitions.4"), ("value_error", "tier_definitions.5")])]
#[case::fallback_then_ttl(r#"{"session_affinity_ttl_seconds":0,"fallback_tier":" "}"#, &[("value_error", "fallback_tier"), ("greater_than", "session_affinity_ttl_seconds")])]
#[case::operator_sections(r#"{"classification_examples":"  ","classification_prompt":" "}"#, &[("value_error", "classification_prompt"), ("value_error", "classification_examples")])]
#[case::section_limits(r#"{"classification_prompt":"@2001","classification_examples":"@4001"}"#, &[("value_error", "classification_prompt"), ("value_error", "classification_examples")])]
#[case::labels(r#"{"tier_labels":{"unknown":"b"}}"#, &[("enum", "tier_labels.unknown.[key]")])]
#[case::dimension_fields(r#"{"custom_dimensions":[{}]}"#, &[("missing", "custom_dimensions.0.name"), ("missing", "custom_dimensions.0.weight")])]
#[case::dimension_weight(r#"{"custom_dimensions":[{"name":"test","weight":0,"keywords":["k"]}]}"#, &[("greater_than", "custom_dimensions.0.weight")])]
#[case::mixed_dimensions(r#"{"custom_dimensions":[{"name":"","weight":2,"keywords":["k"]},{"name":"1a","weight":0,"keywords":["k"],"scoring_mode":"count","extra":true}],"fallback_tier":" ","session_affinity_ttl_seconds":0}"#, &[("value_error", "fallback_tier"), ("string_too_short", "custom_dimensions.0.name"), ("less_than_equal", "custom_dimensions.0.weight"), ("string_pattern_mismatch", "custom_dimensions.1.name"), ("greater_than", "custom_dimensions.1.weight"), ("literal_error", "custom_dimensions.1.scoring_mode"), ("extra_forbidden", "custom_dimensions.1.extra"), ("greater_than", "session_affinity_ttl_seconds")])]
#[case::name_length(r#"{"custom_dimensions":[{"name":"@65","weight":1,"keywords":["k"]}]}"#, &[("string_too_long", "custom_dimensions.0.name")])]
#[case::matcher_lengths(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":["","@257"],"patterns":["","@257"]}]}"#, &[("string_too_short", "custom_dimensions.0.keywords.0"), ("string_too_long", "custom_dimensions.0.keywords.1"), ("string_too_short", "custom_dimensions.0.patterns.0"), ("string_too_long", "custom_dimensions.0.patterns.1")])]
#[case::matcher_counts(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":["@keywords"],"patterns":["@keywords"]}]}"#, &[("too_long", "custom_dimensions.0.keywords"), ("too_long", "custom_dimensions.0.patterns")])]
#[case::matcher_overflow(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":["","@keywords"],"patterns":[false,"@keywords"]}]}"#, &[("too_long", "custom_dimensions.0.keywords"), ("too_long", "custom_dimensions.0.patterns")])]
#[case::matcher_at_limit(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":["","@limit"]}]}"#, &[("string_too_short", "custom_dimensions.0.keywords.0")])]
#[case::discarded_paths(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":["@invalid","@keywords"]}]}"#, &[("too_long", "custom_dimensions.0.keywords")])]
#[case::matcher_rules(r#"{"custom_dimensions":[{"name":"a","weight":1,"keywords":[]},{"name":"a","weight":1,"keywords":[" "]},{"name":"a","weight":1,"keywords":["k"],"patterns":["a+"]}]}"#, &[("value_error", "custom_dimensions.0"), ("value_error", "custom_dimensions.1"), ("value_error", "custom_dimensions.2")])]
#[case::dimension_count(r#"{"custom_dimensions":["@dimensions"]}"#, &[("too_long", "custom_dimensions")])]
#[case::dimension_overflow(r#"{"fallback_tier":" ","custom_dimensions":[{},"@dimensions"],"match_threshold":2}"#, &[("value_error", "fallback_tier"), ("too_long", "custom_dimensions"), ("less_than_equal", "match_threshold")])]
#[case::classifier_kind(r#"{"classifier_type":"other"}"#, &[("literal_error", "classifier_type")])]
#[case::heuristic_low(r#"{"heuristic_v2_success_threshold":-1}"#, &[("greater_than_equal", "heuristic_v2_success_threshold")])]
#[case::heuristic_high(r#"{"heuristic_v2_success_threshold":2}"#, &[("less_than_equal", "heuristic_v2_success_threshold")])]
#[case::heuristic_strict(r#"{"heuristic_v2_success_threshold":"1"}"#, &[("float_type", "heuristic_v2_success_threshold")])]
#[case::margin_low(r#"{"hybrid_boundary_margin":-1}"#, &[("greater_than_equal", "hybrid_boundary_margin")])]
#[case::margin_high(r#"{"hybrid_boundary_margin":2}"#, &[("less_than_equal", "hybrid_boundary_margin")])]
#[case::plugins(r#"{"plugins":[],"classifier_plugin":{},"classifier_plugin_timeout_ms":0}"#, &[("none_required", "classifier_plugin"), ("greater_than", "classifier_plugin_timeout_ms"), ("none_required", "plugins")])]
#[case::fallback_policy(r#"{"classifier_fallback":"other"}"#, &[("literal_error", "classifier_fallback")])]
#[case::context_bounds(r#"{"classifier_context_window_size":-1,"classifier_context_budget_chars":-1,"classifier_context_per_turn_chars":0}"#, &[("greater_than_equal", "classifier_context_window_size"), ("greater_than_equal", "classifier_context_budget_chars"), ("greater_than", "classifier_context_per_turn_chars")])]
#[case::weights_low(r#"{"adaptive_weights":{"quality":-1,"cost":-1}}"#, &[("greater_than_equal", "adaptive_weights.quality"), ("greater_than_equal", "adaptive_weights.cost")])]
#[case::weights_high(r#"{"adaptive_weights":{"quality":2,"cost":2}}"#, &[("less_than_equal", "adaptive_weights.quality"), ("less_than_equal", "adaptive_weights.cost")])]
#[case::sum(r#"{"adaptive_weights":{"quality":0.4,"cost":0.4}}"#, &[("value_error", "adaptive_weights.cost")])]
#[case::invalid_quality(r#"{"adaptive_weights":{"quality":2,"cost":0.5}}"#, &[("less_than_equal", "adaptive_weights.quality"), ("value_error", "adaptive_weights.cost")])]
#[case::default_cost(r#"{"adaptive_weights":{"quality":0.5}}"#, &[])]
#[case::penalty(r#"{"tier_distance_penalty":-1}"#, &[("greater_than_equal", "tier_distance_penalty")])]
#[case::eligible(r#"{"adaptive_eligible":"other"}"#, &[("literal_error", "adaptive_eligible")])]
#[case::patterns(r#"{"escalation_keywords":[" "],"plan_mode_patterns":[" "],"housekeeping_patterns":[" "],"plan_mode_min_tier":" SIMPLE "}"#, &[])]
#[case::rule_fields(r#"{"keyword_tier_rules":[{},{"keywords":[],"tier":"SIMPLE"},{"keywords":[" "],"tier":"MEDIUM"}]}"#, &[("missing", "keyword_tier_rules.0.keywords"), ("missing", "keyword_tier_rules.0.tier"), ("too_short", "keyword_tier_rules.1.keywords"), ("value_error", "keyword_tier_rules.2")])]
#[case::normalized_rule(r#"{"keyword_tier_rules":[{"keywords":[" "," a "],"tier":" SIMPLE "}]}"#, &[])]
#[case::stall_bounds(r#"{"stall_escalation_repeat_threshold":1,"stall_escalation_window":0}"#, &[("greater_than", "stall_escalation_window"), ("greater_than_equal", "stall_escalation_repeat_threshold")])]
#[case::nullable(r#"{"context_compaction":null,"reminder_markers":null,"classification_examples":null}"#, &[])]
#[case::nonnull(r#"{"match_threshold":null,"session_affinity_ttl_seconds":null,"classifier_llm_config":{"model":null,"vision":null}}"#, &[("string_type","classifier_llm_config.model"),("model_type","classifier_llm_config.vision"),("float_type","match_threshold"),("int_type","session_affinity_ttl_seconds")])]
#[case::disabled_compaction(r#"{"context_compaction":false}"#, &[])]
#[case::enabled_compaction(r#"{"context_compaction":{}}"#, &[])]
#[case::compaction_union(r#"{"context_compaction":true}"#, &[("model_type", "context_compaction.ContextCompactionConfig"), ("literal_error", "context_compaction.literal[False]")])]
#[case::compaction_bounds(r#"{"context_compaction":{"trigger_ratio":1,"max_tokens":511}}"#, &[("less_than", "context_compaction.ContextCompactionConfig.trigger_ratio"), ("greater_than_equal", "context_compaction.ContextCompactionConfig.max_tokens"), ("literal_error", "context_compaction.literal[False]")])]
#[case::compaction_fields(r#"{"context_compaction":{"trigger_ratio":0,"model":"","timeout_seconds":0,"extra":true}}"#, &[("string_too_short", "context_compaction.ContextCompactionConfig.model"), ("greater_than", "context_compaction.ContextCompactionConfig.trigger_ratio"), ("greater_than", "context_compaction.ContextCompactionConfig.timeout_seconds"), ("extra_forbidden", "context_compaction.ContextCompactionConfig.extra"), ("literal_error", "context_compaction.literal[False]")])]
#[case::buffer_low(r#"{"context_window_escalation_buffer":0}"#, &[("greater_than", "context_window_escalation_buffer")])]
#[case::buffer_high(r#"{"context_window_escalation_buffer":2}"#, &[("less_than_equal", "context_window_escalation_buffer")])]
#[case::match_low(r#"{"match_threshold":-1}"#, &[("greater_than_equal", "match_threshold")])]
#[case::match_high(r#"{"match_threshold":2}"#, &[("less_than_equal", "match_threshold")])]
#[case::mode(r#"{"classification_mode":"other"}"#, &[("literal_error", "classification_mode")])]
#[case::cache(r#"{"cache_aware_routing_output_tokens":-1,"cache_aware_routing_timeout_ms":0}"#, &[("greater_than_equal", "cache_aware_routing_output_tokens"), ("greater_than", "cache_aware_routing_timeout_ms")])]
#[case::marker_count(r#"{"reminder_markers":[]}"#, &[("too_short", "reminder_markers")])]
#[case::marker_fields(r#"{"reminder_markers":[{},{"open":" ","close":"b"},{"open":"c","close":"d"}]}"#, &[("missing", "reminder_markers.0.open"), ("missing", "reminder_markers.0.close"), ("value_error", "reminder_markers.1")])]
#[case::no_valid_markers(r#"{"reminder_markers":[{"open":" X ","close":"x"},{"open":"y","close":"y"}]}"#, &[("value_error", "reminder_markers.0"), ("value_error", "reminder_markers.1"), ("too_short", "reminder_markers")])]
#[case::required(r#"{"classifier_llm_config":{}}"#, &[("missing", "classifier_llm_config.model")])]
#[case::vision(r#"{"classifier_llm_config":{"model":"j","vision":{"max_images":0}}}"#, &[("greater_than_equal", "classifier_llm_config.vision.max_images")])]
#[case::reasoning(r#"{"classifier_llm_config":{"model":"j","reasoning_effort":"other"}}"#, &[("literal_error", "classifier_llm_config.reasoning_effort")])]
#[case::cooldown(r#"{"classifier_llm_config":{"model":"j","circuit_breaker_cooldown_seconds":0}}"#, &[("greater_than", "classifier_llm_config.circuit_breaker_cooldown_seconds")])]
#[case::rubric(r#"{"classifier_llm_config":{"model":"j","classification_rubric":"other"}}"#, &[("enum", "classifier_llm_config.classification_rubric")])]
#[case::blank_system(r#"{"classifier_llm_config":{"model":"j","system_prompt":" "}}"#, &[("value_error", "classifier_llm_config.system_prompt")])]
#[case::rubric_conflict(r#"{"classifier_llm_config":{"model":"j","classification_rubric":"legacy","system_prompt":"p"}}"#, &[("value_error", "classifier_llm_config")])]
#[case::deployment_length(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":""}}"#, &[("string_too_short", "jev_classifier_config.deployment_name")])]
#[case::deployment_blank(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":" "}}"#, &[("value_error", "jev_classifier_config")])]
#[case::independent_models(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"d","api_key":"fixture"},"fallback_tier":" ","reminder_markers":[{"open":"x","close":"x"}]}"#, &[("value_error", "fallback_tier"), ("value_error", "jev_classifier_config"), ("value_error", "reminder_markers.0"), ("too_short", "reminder_markers")])]
#[case::deployment_key(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"d","api_key":"fixture"}}"#, &[("value_error", "jev_classifier_config")])]
#[case::deployment_base(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"d","api_base":"x"}}"#, &[("value_error", "jev_classifier_config")])]
#[case::base_without_key(r#"{"classifier_type":"jev","jev_classifier_config":{"api_base":"x"}}"#, &[("value_error", "jev_classifier_config")])]
#[case::skip_connection(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"d","api_key":"fixture","timeout_ms":0}}"#, &[("greater_than_equal", "jev_classifier_config.timeout_ms")])]
#[case::direct_fields(r#"{"classifier_type":"jev","jev_classifier_config":{"api_key":" ","instructions":" ","circuit_breaker_cooldown_seconds":0,"extra":1}}"#, &[("value_error", "jev_classifier_config.api_key"), ("value_error", "jev_classifier_config.instructions"), ("greater_than", "jev_classifier_config.circuit_breaker_cooldown_seconds"), ("extra_forbidden", "jev_classifier_config.extra")])]
#[case::capability_required(r#"{"capability_classifier_config":{}}"#, &[("missing", "capability_classifier_config.efficient_tier"), ("missing", "capability_classifier_config.capable_tier"), ("missing", "capability_classifier_config.base_threshold")])]
#[case::tier_names(r#"{"capability_classifier_config":{"efficient_tier":" ","capable_tier":" ","base_threshold":0}}"#, &[("value_error", "capability_classifier_config.efficient_tier"), ("value_error", "capability_classifier_config.capable_tier")])]
#[case::lower_policy(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":-1,"threshold_step":-1,"max_output_tokens":0}}"#, &[("greater_than_equal", "capability_classifier_config.base_threshold"), ("greater_than_equal", "capability_classifier_config.threshold_step"), ("greater_than_equal", "capability_classifier_config.max_output_tokens")])]
#[case::upper_policy(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":2}}"#, &[("less_than_equal", "capability_classifier_config.base_threshold")])]
#[case::capability_format(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0,"response_format":"other","extra":1}}"#, &[("literal_error", "capability_classifier_config.response_format"), ("extra_forbidden", "capability_classifier_config.extra")])]
#[case::threshold_sum(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":1,"threshold_step":0.1}}"#, &[("value_error", "capability_classifier_config")])]
#[case::calibration_required(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0,"calibration":{}}}"#, &[("missing", "capability_classifier_config.calibration.version"), ("missing", "capability_classifier_config.calibration.slope"), ("missing", "capability_classifier_config.calibration.intercept")])]
#[case::lower_calibration(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0,"calibration":{"version":"","slope":-1,"intercept":-21}}}"#, &[("string_too_short", "capability_classifier_config.calibration.version"), ("greater_than_equal", "capability_classifier_config.calibration.slope"), ("greater_than_equal", "capability_classifier_config.calibration.intercept")])]
#[case::upper_calibration(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0,"calibration":{"version":" v","slope":21,"intercept":21,"extra":1}}}"#, &[("string_pattern_mismatch", "capability_classifier_config.calibration.version"), ("less_than_equal", "capability_classifier_config.calibration.slope"), ("less_than_equal", "capability_classifier_config.calibration.intercept"), ("extra_forbidden", "capability_classifier_config.calibration.extra")])]
#[case::strict_policy(r#"{"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":"0","threshold_step":"1","calibration":{"version":"v","slope":"1","intercept":"1"}}}"#, &[("float_type", "capability_classifier_config.base_threshold"), ("float_type", "capability_classifier_config.threshold_step"), ("float_type", "capability_classifier_config.calibration.slope"), ("float_type", "capability_classifier_config.calibration.intercept")])]
#[case::gap_required(r#"{"llm_v2_config":{}}"#, &[("missing", "llm_v2_config.max_quality_gap")])]
#[case::missing_profiles(r#"{"llm_v2_config":{"max_quality_gap":0}}"#, &[("value_error", "llm_v2_config")])]
#[case::blank_profiles(r#"{"llm_v2_config":{"max_quality_gap":0,"efficient_profile":" ","capable_profile":" ","harness":" "}}"#, &[("string_too_short", "llm_v2_config.efficient_profile"), ("string_too_short", "llm_v2_config.capable_profile"), ("string_too_short", "llm_v2_config.harness")])]
#[case::profile_caps(r#"{"llm_v2_config":{"max_quality_gap":0,"efficient_profile":"@4001","capable_profile":"@4001","harness":"@4001"}}"#, &[("string_too_long", "llm_v2_config.efficient_profile"), ("string_too_long", "llm_v2_config.capable_profile"), ("string_too_long", "llm_v2_config.harness")])]
#[case::unknown_preset(r#"{"llm_v2_config":{"max_quality_gap":0,"efficient_profile":"p","capable_profile":"p","harness":"h","harness_preset":"missing"}}"#, &[("value_error", "llm_v2_config")])]
#[case::gap_low(r#"{"llm_v2_config":{"max_quality_gap":-1,"max_output_tokens":0}}"#, &[("greater_than_equal", "llm_v2_config.max_quality_gap"), ("greater_than_equal", "llm_v2_config.max_output_tokens")])]
#[case::gap_high(r#"{"llm_v2_config":{"max_quality_gap":2}}"#, &[("less_than_equal", "llm_v2_config.max_quality_gap")])]
#[case::solver_format(r#"{"llm_v2_config":{"max_quality_gap":0,"response_format":"other","extra":1}}"#, &[("literal_error", "llm_v2_config.response_format"), ("extra_forbidden", "llm_v2_config.extra")])]
#[case::solver_calibration(r#"{"llm_v2_config":{"max_quality_gap":0,"calibration":{}}}"#, &[("missing", "llm_v2_config.calibration.version"), ("missing", "llm_v2_config.calibration.prompt_version"), ("missing", "llm_v2_config.calibration.efficient"), ("missing", "llm_v2_config.calibration.capable")])]
#[case::solver_version(r#"{"llm_v2_config":{"max_quality_gap":0,"calibration":{"version":" ","prompt_version":"v","efficient":{},"capable":{},"extra":1}}}"#, &[("string_too_short", "llm_v2_config.calibration.version"), ("literal_error", "llm_v2_config.calibration.prompt_version"), ("missing", "llm_v2_config.calibration.efficient.slope"), ("missing", "llm_v2_config.calibration.efficient.intercept"), ("missing", "llm_v2_config.calibration.capable.slope"), ("missing", "llm_v2_config.calibration.capable.intercept"), ("extra_forbidden", "llm_v2_config.calibration.extra")])]
#[case::solver_slopes(r#"{"llm_v2_config":{"max_quality_gap":0,"calibration":{"version":"@513","prompt_version":"llm-v2-1","efficient":{"slope":0,"intercept":1},"capable":{"slope":0,"intercept":1,"extra":1}}}}"#, &[("string_too_long", "llm_v2_config.calibration.version"), ("greater_than", "llm_v2_config.calibration.efficient.slope"), ("greater_than", "llm_v2_config.calibration.capable.slope"), ("extra_forbidden", "llm_v2_config.calibration.capable.extra")])]
#[case::builtin(r#"{"heuristic_v2_artifact":"ultrafeedback"}"#, &[])]
#[case::unknown(r#"{"heuristic_v2_artifact":"other"}"#, &[("model_type", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact]"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::missing(r#"{"heuristic_v2_artifact":{}}"#, &[("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::schema(r#"{"heuristic_v2_artifact":{"schema_version":2,"global_statistics":[]}}"#, &[("literal_error", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].schema_version"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::global_keys(r#"{"heuristic_v2_artifact":{"global_statistics":[]}}"#, &[("value_error", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact]"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::required_statistics(r#"{"heuristic_v2_artifact":{"global_statistics":[{}],"domain_statistics":[{}],"cohort_statistics":[{}]}}"#, &[("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.tier"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.successes"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.observations"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_statistics.0.tier"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_statistics.0.successes"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_statistics.0.observations"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_statistics.0.request_type"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_statistics.0.tier"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_statistics.0.successes"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_statistics.0.observations"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_statistics.0.cohort"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::tier_bounds(r#"{"heuristic_v2_artifact":{"global_statistics":[{"tier":0,"successes":-1,"observations":0},{"tier":5,"successes":0,"observations":1}]}}"#, &[("greater_than_equal", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.tier"), ("greater_than_equal", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.successes"), ("greater_than", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0.observations"), ("less_than_equal", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.1.tier"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::statistic_keys(r#"{"heuristic_v2_artifact":{"global_statistics":[],"domain_statistics":[{"tier":1,"successes":0,"observations":1,"request_type":"bad"}],"cohort_statistics":[{"tier":1,"successes":0,"observations":1,"cohort":""}]}}"#, &[("enum", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_statistics.0.request_type"), ("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_statistics.0.cohort"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::counts(r#"{"heuristic_v2_artifact":{"global_statistics":[{"tier":1,"successes":2,"observations":1}]}}"#, &[("value_error", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].global_statistics.0"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::prior_mass(r#"{"heuristic_v2_artifact":{"global_statistics":[],"domain_prior_mass":0,"cohort_prior_mass":0}}"#, &[("greater_than", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].domain_prior_mass"), ("greater_than", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].cohort_prior_mass"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::lower_threshold(r#"{"heuristic_v2_artifact":{"global_statistics":[],"routing_threshold":-1}}"#, &[("greater_than_equal", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].routing_threshold"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::upper_threshold(r#"{"heuristic_v2_artifact":{"global_statistics":[],"routing_threshold":2}}"#, &[("less_than_equal", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].routing_threshold"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::dataset_required(r#"{"heuristic_v2_artifact":{"global_statistics":[],"datasets":[{}]}}"#, &[("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.name"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.url"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.license"), ("missing", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.rows"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::dataset_fields(r#"{"heuristic_v2_artifact":{"global_statistics":[],"datasets":[{"name":"","url":"","license":"","rows":0,"success_definition":""}]}}"#, &[("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.name"), ("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.url"), ("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.license"), ("greater_than", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.rows"), ("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].datasets.0.success_definition"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::definitions(r#"{"heuristic_v2_artifact":{"global_statistics":[],"split_method":"","success_definition":""}}"#, &[("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].success_definition"), ("string_too_short", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact].split_method"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::inline(r#"{"heuristic_v2_artifact":{"global_statistics":[{"tier":1,"successes":0,"observations":1},{"tier":2,"successes":0,"observations":1},{"tier":3,"successes":0,"observations":1},{"tier":4,"successes":0,"observations":1}]}}"#, &[])]
#[case::domain_keys(r#"{"heuristic_v2_artifact":{"global_statistics":[{"tier":1,"successes":0,"observations":1},{"tier":2,"successes":0,"observations":1},{"tier":3,"successes":0,"observations":1},{"tier":4,"successes":0,"observations":1}],"domain_statistics":[{"tier":1,"successes":0,"observations":1,"request_type":"general"},{"tier":1,"successes":0,"observations":1,"request_type":"general"}]}}"#, &[("value_error", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact]"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::cohort_keys(r#"{"heuristic_v2_artifact":{"global_statistics":[{"tier":1,"successes":0,"observations":1},{"tier":2,"successes":0,"observations":1},{"tier":3,"successes":0,"observations":1},{"tier":4,"successes":0,"observations":1}],"cohort_statistics":[{"tier":1,"successes":0,"observations":1,"cohort":"x"},{"tier":1,"successes":0,"observations":1,"cohort":"x"}]}}"#, &[("value_error", "heuristic_v2_artifact.function-after[_statistics_are_unique(), TrainedTierArtifact]"), ("literal_error", "heuristic_v2_artifact.literal['ultrafeedback']")])]
#[case::plan_floor(r#"{"plan_mode_min_tier":"missing"}"#, &[("value_error", "")])]
#[case::needs_llm(r#"{"classifier_type":"llm"}"#, &[("value_error", "")])]
#[case::needs_plugin(r#"{"classifier_type":"custom"}"#, &[("value_error", "")])]
#[case::needs_capability(r#"{"classifier_type":"capability","classifier_llm_config":{"model":"j"}}"#, &[("value_error", "")])]
#[case::needs_jev(r#"{"classifier_type":"jev"}"#, &[("value_error", "")])]
#[case::unused_jev(r#"{"jev_classifier_config":{}}"#, &[("value_error", "")])]
#[case::tier_order(r#"{"classifier_type":"capability","classifier_llm_config":{"model":"j"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0},"tiers":{"SIMPLE":"s"}}"#, &[("value_error", "")])]
#[case::prompt_policy(r#"{"classifier_type":"capability","classifier_llm_config":{"model":"j"},"capability_classifier_config":{"efficient_tier":"SIMPLE","capable_tier":"MEDIUM","base_threshold":0},"classification_prompt":"p"}"#, &[("value_error", "")])]
#[case::needs_v2(r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"j"}}"#, &[("value_error", "")])]
#[case::solver_pools(r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"j"},"llm_v2_config":{"efficient_profile":"a","capable_profile":"b","harness":"t","max_quality_gap":0}}"#, &[("value_error", "")])]
#[case::reserved_dimension(r#"{"custom_dimensions":[{"name":"tokenCount","weight":1,"keywords":["k"]}]}"#, &[("value_error", "")])]
#[case::gate(r#"{"classifier_type":"heuristic_first","classifier_llm_config":{"model":"j"},"heuristic_first_max_tier":" REASONING "}"#, &[("value_error", "")])]
#[case::hybrid(r#"{"classifier_type":"hybrid","classifier_llm_config":{"model":"j"}}"#, &[("value_error", "")])]
#[case::non_reasoning(r#"{"enable_non_reasoning_tier":true}"#, &[("value_error", "")])]
#[case::fallback(r#"{"fallback_tier":"SIMPLE"}"#, &[("value_error", "")])]
#[case::custom_tiers(r#"{"tier_definitions":[{"name":"SIMPLE"}]}"#, &[("value_error", "")])]
#[case::opening(r#"{"classification_prompt":"p"}"#, &[("value_error", "")])]
#[case::keyword_tier(r#"{"keyword_tier_rules":[{"keywords":["a"],"tier":"OTHER"}]}"#, &[("value_error", "")])]
#[case::pools(r#"{"adaptive":true,"tiers":{"SIMPLE":[]}}"#, &[("value_error", "")])]
#[case::semantic(r#"{"semantic_keyword_matching":true}"#, &[("value_error", "")])]
#[case::label_shadow(r#"{"tier_labels":{"MEDIUM":"SIMPLE"}}"#, &[("value_error", "")])]
#[case::plugins_adaptive(r#"{"plugins":[{}],"adaptive":true}"#, &[("none_required", "plugins")])]
#[case::stall(r#"{"stall_escalation_enabled":true,"session_affinity":true}"#, &[("value_error", "")])]
#[case::placement(r#"{"tiers":{"SIMPLE":{"model_name":"a","litellm_params":{"adaptive":true}}}}"#, &[("value_error", "")])]
#[case::dimensions_at_limit(r#"{"custom_dimensions":[{"name":"bad","weight":0,"keywords":["k"]},"@dimension_limit"]}"#, &[("greater_than", "custom_dimensions.0.weight")])]
#[case::mixed_choices(r#"{"classifier_type":"llm","classifier_fallback":"bad","classifier_llm_config":{"model":"judge","reasoning_effort":"bad","classification_rubric":"bad"}}"#, &[("literal_error", "classifier_llm_config.reasoning_effort"), ("enum", "classifier_llm_config.classification_rubric"), ("literal_error", "classifier_fallback")])]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] config: &str, #[case] issues: &[(&str, &str)]) {
    let fields = expand(config);
    let request = format!(r#"{{"prompt":"hi","complexity_router_config":{fields}}}"#);
    let result = route_probe(request.as_bytes());
    if issues.is_empty() {
        result.unwrap();
        return;
    }
    let response = failure(result.unwrap_err());
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    let report: Report = serde_json::from_slice(&bytes).unwrap();
    let actual: Vec<_> = report
        .detail
        .into_iter()
        .map(|item| (item.kind, item.loc))
        .collect();
    let expected: Vec<_> = issues
        .iter()
        .map(|&(kind, path)| (kind.to_owned(), location(path)))
        .collect();
    assert_eq!(actual, expected);
}
