use self::Rule::{
    Boolean, Choice, Dictionary, List, Literal, Matchers, Maybe, Nested, Null, Number, Required,
    Rows, Strings, Text, Union,
};
use super::Kind;
use betterlite_router::two_solver_classifier::config::PROMPT_VERSION;
use std::ops::Bound::{self, Excluded, Included, Unbounded};

#[derive(Clone, Copy)]
pub(super) enum Validator {
    ClassifierType,
    ClassifierFallback,
    ReasoningEffort,
    Rubric,
    RequestType,
    ArtifactSchemaVersion,
}

#[derive(Clone, Copy)]
pub(super) enum Rule {
    Required(&'static Self),
    Maybe(&'static Self),
    Nested(Model),
    Rows(Model),
    Dictionary,
    List,
    Strings,
    Matchers,
    Union(Model, &'static str, &'static str),
    Boolean,
    Text,
    Number(Kind, Bound<f64>, Bound<f64>),
    Choice(Validator),
    Literal(&'static [&'static str]),
    Null,
}

// Keep the wire names, field order and validation rules together for every model.
macro_rules! models {
    ($($model:ident ($strict:literal) { $($field:literal: $rule:expr),+ $(,)? })+) => {
        #[derive(Clone, Copy)]
        pub(super) enum Model { $($model),+ }

        impl Model {
            pub(super) const fn strict(self) -> bool {
                match self { $(Self::$model => $strict),+ }
            }
            pub(super) const fn fields(self) -> &'static [(&'static str, Rule)] {
                match self {
                    $(Self::$model => &[$(($field, $rule)),+]),+
                }
            }
        }
    };
}

const FLOAT: Rule = Number(Kind::Float, Unbounded, Unbounded);
const UNIT: Rule = Number(Kind::Float, Included(0.0_f64), Included(1.0_f64));
const FRACTION: Rule = Number(Kind::Float, Excluded(0.0_f64), Included(1.0_f64));
const POSITIVE: Rule = Number(Kind::Float, Excluded(0.0_f64), Unbounded);
const NONNEGATIVE: Rule = Number(Kind::Float, Included(0.0_f64), Unbounded);
const COUNT: Rule = Number(Kind::Integer, Excluded(0.0_f64), Unbounded);
const SIZE: Rule = Number(Kind::Integer, Included(0.0_f64), Unbounded);
const LIMIT: Rule = Number(Kind::Integer, Included(1.0_f64), Unbounded);
const TIER: Rule = Number(Kind::Integer, Included(1.0_f64), Included(4.0_f64));
const FORMAT: Rule = Literal(&["json_schema", "json_object"]);
models! {
    Router (false) {
        "tiers": Dictionary, "tier_model_configs": Dictionary, "enable_non_reasoning_tier": Boolean,
        "tier_definitions": Maybe(&Rows(Model::Definition)), "fallback_tier": Maybe(&Text), "classification_prompt": Maybe(&Text),
        "classification_examples": Maybe(&Text), "tier_labels": Dictionary, "tier_boundaries": Dictionary,
        "reasoning_override_min_score": Maybe(&FLOAT), "token_thresholds": Dictionary, "dimension_weights": Dictionary,
        "custom_dimensions": Rows(Model::Dimension), "code_keywords": Maybe(&List), "reasoning_keywords": Maybe(&List),
        "technical_keywords": Maybe(&List), "custom_technical_keywords": Maybe(&List), "simple_keywords": Maybe(&List),
        "default_model": Maybe(&Text), "return_raw_model_name": Boolean, "classifier_type": Choice(Validator::ClassifierType),
        "llm_v2_config": Maybe(&Nested(Model::Joint)), "heuristic_v2_artifact": Union(Model::Artifact,
            "function-after[_statistics_are_unique(), TrainedTierArtifact]", "literal['ultrafeedback']"),
        "heuristic_v2_success_threshold": Maybe(&UNIT), "classifier_llm_config": Maybe(&Nested(Model::Classifier)),
        "capability_classifier_config": Maybe(&Nested(Model::Capability)), "jev_classifier_config": Maybe(&Nested(Model::Jev)),
        "heuristic_first_max_tier": Maybe(&Text), "hybrid_boundary_margin": Maybe(&UNIT), "classifier_plugin": Null,
        "classifier_plugin_timeout_ms": COUNT, "classifier_fallback": Choice(Validator::ClassifierFallback),
        "classifier_context_window_size": SIZE, "classifier_context_budget_chars": SIZE,
        "classifier_context_per_turn_chars": Maybe(&COUNT), "classifier_context_include_assistant_turns": Boolean,
        "adaptive": Boolean, "adaptive_weights": Nested(Model::Weights), "tier_distance_penalty": NONNEGATIVE,
        "adaptive_eligible": Literal(&["all", "classified_tier"]), "escalation_keywords": Maybe(&List),
        "keyword_tier_rules": Maybe(&Rows(Model::Keyword)), "stall_escalation_enabled": Boolean,
        "stall_escalation_window": COUNT, "stall_escalation_repeat_threshold": Number(Kind::Integer, Included(2.0_f64), Unbounded),
        "plan_mode_min_tier": Maybe(&Text), "plan_mode_patterns": Maybe(&Strings), "max_tokens_from_tier_model": Boolean,
        "route_housekeeping_to_cheapest_tier": Boolean, "housekeeping_patterns": Maybe(&Strings),
        "context_compaction": Union(Model::Compaction, "ContextCompactionConfig", "literal[False]"), "enable_context_window_escalation": Boolean,
        "context_window_escalation_buffer": FRACTION, "modality_routing": Boolean, "modality_pin_override": Boolean,
        "semantic_keyword_matching": Boolean, "embedding_model": Maybe(&Text), "match_threshold": UNIT,
        "classification_mode": Literal(&["every_request", "user_turn"]), "cache_aware_routing": Boolean,
        "cache_aware_routing_output_tokens": SIZE, "cache_aware_routing_timeout_ms": COUNT,
        "session_affinity": Boolean, "deployment_affinity": Boolean, "session_affinity_ttl_seconds": COUNT,
        "plugins": Null, "reminder_markers": Maybe(&Rows(Model::Marker)),
    }
    Definition (false) { "name": Required(&Text), "description": Maybe(&Text) }
    Entry (false) { "model_name": Required(&Text), "litellm_params": Dictionary }
    Marker (false) { "open": Required(&Text), "close": Required(&Text) }
    Keyword (false) { "keywords": Required(&List), "tier": Required(&Text) }
    Dimension (true) {
        "name": Required(&Text), "weight": Required(&FRACTION), "keywords": Matchers, "patterns": Matchers,
        "scoring_mode": Literal(&["binary", "match_count"]),
    }
    Compaction (true) {
        "model": Maybe(&Text), "trigger_ratio": Number(Kind::Float, Excluded(0.0_f64), Excluded(1.0_f64)),
        "max_tokens": Number(Kind::Integer, Included(512.0_f64), Unbounded), "timeout_seconds": POSITIVE
    }
    Weights (false) { "quality": UNIT, "cost": UNIT }
    Classifier (false) {
        "model": Required(&Text), "vision": Nested(Model::Vision), "reasoning_effort": Maybe(&Choice(Validator::ReasoningEffort)),
        "timeout_ms": Number(Kind::Integer, Unbounded, Unbounded), "circuit_breaker_enabled": Boolean, "circuit_breaker_cooldown_seconds": POSITIVE,
        "classification_rubric": Maybe(&Choice(Validator::Rubric)), "system_prompt": Maybe(&Text),
    }
    Vision (false) { "enabled": Boolean, "max_images": LIMIT }
    Jev (true) {
        "deployment_name": Maybe(&Text), "model": Text, "api_key": Maybe(&Text), "api_base": Maybe(&Text), "timeout_ms": LIMIT,
        "instructions": Maybe(&Text), "circuit_breaker_enabled": Boolean, "circuit_breaker_cooldown_seconds": POSITIVE,
    }
    Capability (true) {
        "efficient_tier": Required(&Text), "capable_tier": Required(&Text), "base_threshold": Required(&UNIT),
        "threshold_step": NONNEGATIVE, "max_output_tokens": LIMIT, "calibration": Maybe(&Nested(Model::Calibration)),
        "response_format": FORMAT,
    }
    Calibration (true) { "version": Required(&Text), "slope": Required(&Number(Kind::Float, Included(0.0_f64), Included(20.0_f64))),
        "intercept": Required(&Number(Kind::Float, Included(-20.0_f64), Included(20.0_f64))) }
    Joint (true) {
        "efficient_tier": Text, "capable_tier": Text, "efficient_profile": Maybe(&Text), "capable_profile": Maybe(&Text),
        "harness": Maybe(&Text), "efficient_profile_preset": Maybe(&Text), "capable_profile_preset": Maybe(&Text),
        "harness_preset": Maybe(&Text), "max_quality_gap": Required(&UNIT), "max_output_tokens": LIMIT,
        "response_format": FORMAT, "calibration": Maybe(&Nested(Model::JointCalibration)),
    }
    JointCalibration (true) {
        "version": Required(&Text), "prompt_version": Required(&Literal(&[PROMPT_VERSION])),
        "efficient": Required(&Nested(Model::Probability)), "capable": Required(&Nested(Model::Probability)),
    }
    Probability (true) { "slope": Required(&POSITIVE), "intercept": Required(&FLOAT) }
    Artifact (false) {
        "schema_version": Choice(Validator::ArtifactSchemaVersion), "global_statistics": Required(&Rows(Model::Global)),
        "domain_statistics": Rows(Model::Domain), "cohort_statistics": Rows(Model::Cohort),
        "domain_prior_mass": POSITIVE, "cohort_prior_mass": POSITIVE, "routing_threshold": UNIT,
        "datasets": Rows(Model::Dataset), "success_definition": Text, "split_method": Text,
    }
    Global (false) { "tier": Required(&TIER), "successes": Required(&NONNEGATIVE), "observations": Required(&POSITIVE) }
    Domain (false) {
        "tier": Required(&TIER), "successes": Required(&NONNEGATIVE), "observations": Required(&POSITIVE),
        "request_type": Required(&Choice(Validator::RequestType)),
    }
    Cohort (false) {
        "tier": Required(&TIER), "successes": Required(&NONNEGATIVE), "observations": Required(&POSITIVE),
        "cohort": Required(&Text),
    }
    Dataset (false) {
        "name": Required(&Text), "url": Required(&Text), "license": Required(&Text),
        "rows": Required(&COUNT), "success_definition": Text,
    }
}
