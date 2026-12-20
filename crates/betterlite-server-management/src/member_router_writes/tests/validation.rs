#![cfg(test)]

use rstest::rstest;

use crate::member_router_writes::config::validate_member_config;

use super::support::obj;

const DEFAULT_NORMALIZED: &str = r#"{"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"classifier_type":"heuristic","semantic_keyword_matching":false}"#;
const SIMPLE_NORMALIZED: &str = r#"{"tiers":{"SIMPLE":"gpt-4o-mini"},"classifier_type":"heuristic","semantic_keyword_matching":false}"#;

enum Check {
    Accepted(&'static str),
    Refused(String),
}

fn at(location: &str) -> String {
    format!("Invalid member auto-router configuration at {location}.")
}

fn check(raw: &str, expected: Check) {
    let result = validate_member_config(&obj(raw));
    match expected {
        Check::Accepted(normalized) => assert_eq!(result.unwrap(), obj(normalized)),
        Check::Refused(message) => assert_eq!(result.unwrap_err().to_string(), message),
    }
}

#[rstest]
#[case::an_empty_configuration_gets_the_defaults("{}", Check::Accepted(DEFAULT_NORMALIZED))]
#[case::a_string_tier(
    r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_list_tier(
    r#"{"tiers": {"MEDIUM": ["gpt-4o-mini", "gpt-4o"]}}"#,
    Check::Accepted(r#"{"tiers":{"MEDIUM":["gpt-4o-mini","gpt-4o"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::an_object_tier_without_params(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini"}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::an_object_tier_list(
    r#"{"tiers": {"SIMPLE": [{"model_name": "gpt-4o-mini"}, {"model_name": "gpt-4o"}]}}"#,
    Check::Accepted(r#"{"tiers":{"SIMPLE":["gpt-4o-mini","gpt-4o"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::null_keys_are_dropped(
    r#"{"tiers": null, "classifier_type": null, "semantic_keyword_matching": null, "default_model": null, "plugins": null, "classifier_plugin": null}"#,
    Check::Accepted(DEFAULT_NORMALIZED),
)]
#[case::other_keys_pass_through(
    r#"{"default_model": "gpt-4o-mini"}"#,
    Check::Accepted(r#"{"default_model":"gpt-4o-mini","tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::an_llm_classifier(
    r#"{"classifier_type": "llm", "classifier_llm_config": {"model": "classifier-model"}}"#,
    Check::Accepted(r#"{"classifier_type":"llm","classifier_llm_config":{"model":"classifier-model"},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::a_jev_classifier(
    r#"{"classifier_type": "jev", "jev_classifier_config": {}}"#,
    Check::Accepted(r#"{"classifier_type":"jev","jev_classifier_config":{},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::a_null_classifier_is_heuristic(
    r#"{"classifier_type": null}"#,
    Check::Accepted(DEFAULT_NORMALIZED)
)]
#[case::semantic_matching_turned_on(
    r#"{"semantic_keyword_matching": true, "embedding_model": "embed-model", "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}]}"#,
    Check::Accepted(r#"{"semantic_keyword_matching":true,"embedding_model":"embed-model","keyword_tier_rules":[{"keywords":["fast"],"tier":"SIMPLE"}],"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"classifier_type":"heuristic"}"#),
)]
#[case::semantic_matching_turned_off(
    r#"{"semantic_keyword_matching": false}"#,
    Check::Accepted(DEFAULT_NORMALIZED)
)]
#[case::tier_model_configs_override_tier_params(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 3.0}}}, "tier_model_configs": {"SIMPLE": [{"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 0.5}}]}}"#,
    Check::Accepted(r#"{"tiers":{"SIMPLE":"gpt-4o-mini"},"tier_model_configs":{"SIMPLE":[{"model_name":"gpt-4o-mini","litellm_params":{"temperature":0.5}}]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::an_out_of_range_tier_param(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 5.0}}}}"#,
    Check::Refused(at("temperature")),
)]
#[case::tier_params_stand_without_a_config(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 0.5}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::tier_model_configs_without_tiers(
    r#"{"tier_model_configs": {"SIMPLE": [{"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 5}}]}}"#,
    Check::Accepted(r#"{"tier_model_configs":{"SIMPLE":[{"model_name":"gpt-4o-mini","litellm_params":{"max_tokens":5}}]},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::a_cross_field_rule_litellm_enforces(
    r#"{"plan_mode_min_tier": "NONEXISTENT"}"#,
    Check::Accepted(r#"{"plan_mode_min_tier":"NONEXISTENT","tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::an_unknown_key(r#"{"mystery": 1}"#, Check::Refused(at("mystery")))]
#[case::a_non_null_plugin(r#"{"plugins": [{"name": "x"}]}"#, Check::Refused(at("plugins")))]
#[case::a_non_null_classifier_plugin(
    r#"{"classifier_plugin": "x"}"#,
    Check::Refused(at("classifier_plugin"))
)]
#[case::tiers_of_the_wrong_type(r#"{"tiers": []}"#, Check::Refused(at("tiers")))]
#[case::a_numeric_tier(r#"{"tiers": {"SIMPLE": 1}}"#, Check::Refused(at("tiers")))]
#[case::a_repeated_model_in_one_tier(
    r#"{"tiers": {"SIMPLE": ["gpt-4o-mini", "gpt-4o-mini"]}}"#,
    Check::Refused(at("tiers"))
)]
#[case::an_object_tier_without_a_model_name(
    r#"{"tiers": {"SIMPLE": {"litellm_params": {}}}}"#,
    Check::Refused(at("model_name"))
)]
#[case::an_object_tier_with_params_of_the_wrong_type(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": "x"}}}"#,
    Check::Refused(at("litellm_params"))
)]
#[case::tier_model_configs_of_the_wrong_type(
    r#"{"tier_model_configs": []}"#,
    Check::Refused(at("tier_model_configs"))
)]
#[case::a_tier_config_that_is_not_a_list(
    r#"{"tier_model_configs": {"SIMPLE": {}}}"#,
    Check::Refused(at("tier_model_configs"))
)]
#[case::a_bare_tier_config_entry(
    r#"{"tier_model_configs": {"SIMPLE": ["gpt-4o-mini"]}}"#,
    Check::Refused(at("tier_model_configs"))
)]
#[case::a_tier_config_entry_without_a_model_name(
    r#"{"tier_model_configs": {"SIMPLE": [{"litellm_params": {}}]}}"#,
    Check::Refused(at("model_name"))
)]
#[case::a_tier_config_with_an_out_of_range_setting(
    r#"{"tier_model_configs": {"SIMPLE": [{"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 5.0}}]}}"#,
    Check::Refused(at("temperature")),
)]
#[case::an_unknown_classifier(
    r#"{"classifier_type": "mystery"}"#,
    Check::Refused(at("classifier_type"))
)]
#[case::a_non_text_classifier(r#"{"classifier_type": 7}"#, Check::Refused(at("classifier_type")))]
#[case::a_custom_classifier(r#"{"classifier_type": "custom"}"#, Check::Refused(at("")))]
#[case::an_llm_classifier_without_its_config(
    r#"{"classifier_type": "llm"}"#,
    Check::Refused(at(""))
)]
#[case::an_llm_classifier_with_a_config_of_the_wrong_type(
    r#"{"classifier_type": "llm", "classifier_llm_config": "x"}"#,
    Check::Refused(at("classifier_llm_config"))
)]
#[case::a_jev_classifier_without_its_config(
    r#"{"classifier_type": "jev"}"#,
    Check::Refused(at(""))
)]
#[case::a_jev_classifier_with_a_null_config(
    r#"{"classifier_type": "jev", "jev_classifier_config": null}"#,
    Check::Refused(at(""))
)]
#[case::a_jev_config_on_another_classifier(
    r#"{"jev_classifier_config": {}}"#,
    Check::Refused(at(""))
)]
#[case::a_non_boolean_semantic_flag(
    r#"{"semantic_keyword_matching": "yes"}"#,
    Check::Refused(at("semantic_keyword_matching"))
)]
#[case::semantic_matching_without_an_embedding_model(
    r#"{"semantic_keyword_matching": true, "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}]}"#,
    Check::Refused(at("")),
)]
#[case::semantic_matching_without_keyword_rules(
    r#"{"semantic_keyword_matching": true, "embedding_model": "embed-model"}"#,
    Check::Refused(at(""))
)]
#[case::semantic_matching_with_empty_keyword_rules(
    r#"{"semantic_keyword_matching": true, "embedding_model": "embed-model", "keyword_tier_rules": []}"#,
    Check::Refused(at("")),
)]
fn member_config_shape_validation(#[case] raw: &str, #[case] expected: Check) {
    check(raw, expected);
}

#[rstest]
#[case::a_null_temperature(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": null}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::the_lowest_temperature(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 0}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::the_highest_temperature(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 2}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_temperature_below_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": -0.001}}}}"#,
    Check::Refused(at("temperature")),
)]
#[case::a_temperature_above_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 2.0001}}}}"#,
    Check::Refused(at("temperature")),
)]
#[case::a_temperature_of_the_wrong_type(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": true}}}}"#,
    Check::Refused(at("temperature")),
)]
#[case::the_lowest_top_p(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"top_p": 0}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::the_highest_top_p(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"top_p": 1}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_top_p_above_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"top_p": 1.0001}}}}"#,
    Check::Refused(at("top_p"))
)]
#[case::a_negative_top_p(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"top_p": -0.001}}}}"#,
    Check::Refused(at("top_p"))
)]
#[case::the_lowest_frequency_penalty(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"frequency_penalty": -2}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::the_highest_presence_penalty(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"presence_penalty": 2}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_frequency_penalty_below_the_magnitude(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"frequency_penalty": -2.0001}}}}"#,
    Check::Refused(at("frequency_penalty")),
)]
#[case::a_presence_penalty_above_the_magnitude(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"presence_penalty": 2.0001}}}}"#,
    Check::Refused(at("presence_penalty")),
)]
#[case::the_smallest_token_limit(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 1}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::the_largest_token_limit(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 1000000}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_zero_token_limit(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 0}}}}"#,
    Check::Refused(at("max_tokens"))
)]
#[case::a_token_limit_above_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 1000001}}}}"#,
    Check::Refused(at("max_tokens")),
)]
#[case::a_fractional_token_limit(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_tokens": 1.5}}}}"#,
    Check::Refused(at("max_tokens")),
)]
#[case::a_zero_completion_limit(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_completion_tokens": 0}}}}"#,
    Check::Refused(at("max_completion_tokens")),
)]
#[case::a_completion_limit_at_the_bound(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_completion_tokens": 1}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::an_output_limit_above_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_output_tokens": 1000001}}}}"#,
    Check::Refused(at("max_output_tokens")),
)]
#[case::an_output_limit_at_the_bound(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"max_output_tokens": 1000000}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_zero_seed(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"seed": 0}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_negative_seed(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"seed": -3}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_fractional_seed(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"seed": 1.5}}}}"#,
    Check::Refused(at("seed"))
)]
#[case::a_text_seed(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"seed": "1"}}}}"#,
    Check::Refused(at("seed"))
)]
#[case::a_null_reasoning_effort(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"reasoning_effort": null}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_text_reasoning_effort(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"reasoning_effort": "high"}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_numeric_reasoning_effort(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"reasoning_effort": 3}}}}"#,
    Check::Refused(at("reasoning_effort")),
)]
#[case::a_null_verbosity(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"verbosity": null}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_known_verbosity(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"verbosity": "low"}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::an_unknown_verbosity(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"verbosity": "loud"}}}}"#,
    Check::Refused(at("verbosity")),
)]
#[case::a_numeric_verbosity(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"verbosity": 1}}}}"#,
    Check::Refused(at("verbosity"))
)]
#[case::a_null_stop(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"stop": null}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_text_stop(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"stop": "STOP"}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_stop_list(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"stop": ["a", "b"]}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_boolean_stop(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"stop": true}}}}"#,
    Check::Refused(at("stop"))
)]
#[case::a_stop_list_with_a_number(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"stop": ["a", 1]}}}}"#,
    Check::Refused(at("stop"))
)]
#[case::a_null_thinking(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": null}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED)
)]
#[case::a_thinking_kind(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled"}}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::an_adaptive_thinking_budget(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "adaptive", "budget_tokens": 1}}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::the_largest_thinking_budget(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled", "budget_tokens": 1000000}}}}}"#,
    Check::Accepted(SIMPLE_NORMALIZED),
)]
#[case::a_text_thinking(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": "x"}}}}"#,
    Check::Refused(at("thinking"))
)]
#[case::thinking_without_a_type(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"budget_tokens": 5}}}}}"#,
    Check::Refused(at("thinking.type")),
)]
#[case::an_unknown_thinking_kind(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "weird"}}}}}"#,
    Check::Refused(at("thinking.type")),
)]
#[case::a_zero_thinking_budget(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled", "budget_tokens": 0}}}}}"#,
    Check::Refused(at("thinking.budget_tokens")),
)]
#[case::a_thinking_budget_above_the_range(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled", "budget_tokens": 1000001}}}}}"#,
    Check::Refused(at("thinking.budget_tokens")),
)]
#[case::a_fractional_thinking_budget(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled", "budget_tokens": 1.5}}}}}"#,
    Check::Refused(at("thinking.budget_tokens")),
)]
#[case::an_unknown_thinking_key(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"thinking": {"type": "enabled", "extra": 1}}}}}"#,
    Check::Refused(at("thinking.extra")),
)]
#[case::an_unknown_generation_setting(
    r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"mystery": 1}}}}"#,
    Check::Refused(at("mystery"))
)]
fn member_config_generation_params(#[case] raw: &str, #[case] expected: Check) {
    check(raw, expected);
}

#[rstest]
#[case::a_jev_deployment(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": "jev-deployment"}}"#,
    Check::Accepted(r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"jev-deployment"},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::a_jev_model(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"model": "custom-jev"}}"#,
    Check::Accepted(r#"{"classifier_type":"jev","jev_classifier_config":{"model":"custom-jev"},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::jev_settings(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"instructions": "rank", "timeout_ms": 1000, "circuit_breaker_enabled": true, "circuit_breaker_cooldown_seconds": 1.5}}"#,
    Check::Accepted(r#"{"classifier_type":"jev","jev_classifier_config":{"instructions":"rank","timeout_ms":1000,"circuit_breaker_enabled":true,"circuit_breaker_cooldown_seconds":1.5},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::null_jev_scalars(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"api_key": null, "deployment_name": null}}"#,
    Check::Accepted(r#"{"classifier_type":"jev","jev_classifier_config":{"api_key":null,"deployment_name":null},"tiers":{"SIMPLE":"gpt-4o-mini","MEDIUM":"gpt-4o","COMPLEX":"claude-sonnet-4-20250514","REASONING":"claude-sonnet-4-20250514"},"semantic_keyword_matching":false}"#),
)]
#[case::a_null_jev_config_on_heuristic(
    r#"{"jev_classifier_config": null}"#,
    Check::Accepted(DEFAULT_NORMALIZED)
)]
#[case::jev_credentials_of_the_right_shape(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"api_base": "http://localhost", "api_key": "sk-test"}}"#,
    Check::Refused(at("jev_classifier_config.api_key")),
)]
#[case::a_jev_api_key(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"api_key": "sk-test"}}"#,
    Check::Refused(at("jev_classifier_config.api_key"))
)]
#[case::a_jev_deployment_with_an_api_key(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": "d", "api_key": "sk-test"}}"#,
    Check::Refused(at("")),
)]
#[case::a_jev_deployment_with_an_api_base(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": "d", "api_base": "http://localhost"}}"#,
    Check::Refused(at("")),
)]
#[case::a_jev_api_base_without_a_key(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"api_base": "http://localhost"}}"#,
    Check::Refused(at(""))
)]
#[case::an_empty_jev_deployment(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": ""}}"#,
    Check::Refused(at("jev_classifier_config.deployment_name"))
)]
#[case::a_blank_jev_deployment(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": " "}}"#,
    Check::Refused(at(""))
)]
#[case::blank_jev_instructions(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"instructions": "  "}}"#,
    Check::Refused(at("jev_classifier_config.instructions"))
)]
#[case::a_blank_key_before_an_invalid_timeout(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"api_key": "  ", "timeout_ms": 0}}"#,
    Check::Refused(at("jev_classifier_config.api_key"))
)]
#[case::a_zero_jev_timeout(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"timeout_ms": 0}}"#,
    Check::Refused(at("jev_classifier_config.timeout_ms"))
)]
#[case::a_fractional_jev_timeout(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"timeout_ms": 1.5}}"#,
    Check::Refused(at("jev_classifier_config.timeout_ms"))
)]
#[case::a_text_jev_breaker_flag(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"circuit_breaker_enabled": "yes"}}"#,
    Check::Refused(at("jev_classifier_config.circuit_breaker_enabled"))
)]
#[case::a_zero_jev_cooldown(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"circuit_breaker_cooldown_seconds": 0}}"#,
    Check::Refused(at("jev_classifier_config.circuit_breaker_cooldown_seconds")),
)]
#[case::a_negative_jev_cooldown(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"circuit_breaker_cooldown_seconds": -1}}"#,
    Check::Refused(at("jev_classifier_config.circuit_breaker_cooldown_seconds")),
)]
#[case::an_unknown_jev_key(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"mystery": 1}}"#,
    Check::Refused(at("jev_classifier_config.mystery"))
)]
#[case::a_numeric_jev_deployment(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": 7}}"#,
    Check::Refused(at("jev_classifier_config.deployment_name"))
)]
#[case::a_boolean_jev_model(
    r#"{"classifier_type": "jev", "jev_classifier_config": {"model": true}}"#,
    Check::Refused(at("jev_classifier_config.model"))
)]
#[case::a_jev_config_of_the_wrong_type(
    r#"{"classifier_type": "jev", "jev_classifier_config": "x"}"#,
    Check::Refused(at("jev_classifier_config"))
)]
fn member_config_jev_validation(#[case] raw: &str, #[case] expected: Check) {
    check(raw, expected);
}

fn refused_at(raw: &str, location: &str) {
    assert_eq!(
        validate_member_config(&obj(raw)).unwrap_err().to_string(),
        at(location)
    );
}

fn accepted(raw: &str) {
    let validated = validate_member_config(&obj(raw)).unwrap();
    assert!(validated.contains_key("tiers"));
}

// ClassifierLLMConfig.model, ClassifierVisionConfig and its two field bounds
#[test]
fn a_classifier_llm_config_keeps_the_base_field_constraints() {
    refused_at(
        r#"{"classifier_llm_config": {}}"#,
        "classifier_llm_config.model",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": 1}}"#,
        "classifier_llm_config.model",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "vision": 1}}"#,
        "classifier_llm_config.vision",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "vision": {"enabled": "yes"}}}"#,
        "classifier_llm_config.vision.enabled",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "vision": {"max_images": 0}}}"#,
        "classifier_llm_config.vision.max_images",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "vision": {"max_images": 1.5}}}"#,
        "classifier_llm_config.vision.max_images",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "vision": {"enabled": "yes", "max_images": 0}}}"#,
        "classifier_llm_config.vision.enabled",
    );
    accepted(
        r#"{"classifier_llm_config": {"model": "m", "vision": {"enabled": true, "max_images": 1}}}"#,
    );
    accepted(r#"{"classifier_llm_config": {"model": "m", "vision": null}}"#);
    accepted(r#"{"classifier_llm_config": {"model": "m", "vision": {"max_images": 3}}}"#);
    accepted(r#"{"classifier_llm_config": {"model": "m", "vision": {"max_images": null}}}"#);
}

#[test]
fn a_classifier_llm_config_keeps_its_tuning_constraints() {
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "reasoning_effort": "ultra"}}"#,
        "classifier_llm_config.reasoning_effort",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "timeout_ms": 1.5}}"#,
        "classifier_llm_config.timeout_ms",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "circuit_breaker_enabled": 2}}"#,
        "classifier_llm_config.circuit_breaker_enabled",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "circuit_breaker_cooldown_seconds": 0}}"#,
        "classifier_llm_config.circuit_breaker_cooldown_seconds",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "classification_rubric": "weird"}}"#,
        "classifier_llm_config.classification_rubric",
    );
    accepted(
        r#"{"classifier_llm_config": {"model": "m", "reasoning_effort": "high", "timeout_ms": 2500, "circuit_breaker_enabled": false, "circuit_breaker_cooldown_seconds": 0.5, "classification_rubric": "agentic"}}"#,
    );
    accepted(r#"{"classifier_llm_config": {"model": "m", "timeout_ms": 0}}"#);
    accepted(r#"{"classifier_llm_config": {"model": "m", "mystery": 1}}"#);
}

#[test]
fn a_classifier_llm_config_keeps_the_prompt_pair_exclusive() {
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "system_prompt": "  "}}"#,
        "classifier_llm_config.system_prompt",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "system_prompt": "x", "classification_rubric": "chat"}}"#,
        "classifier_llm_config",
    );
    refused_at(
        r#"{"classifier_llm_config": {"model": "m", "system_prompt": 1}}"#,
        "classifier_llm_config.system_prompt",
    );
    accepted(r#"{"classifier_llm_config": {"model": "m", "system_prompt": "x"}}"#);
    accepted(r#"{"classifier_llm_config": {"model": "m", "classification_rubric": "chat"}}"#);
    accepted(r#"{"classifier_llm_config": {"model": "m", "system_prompt": null}}"#);
}

// KeywordTierRule.keywords and its at-least-one-non-blank rule, then KeywordTierRule.tier
#[test]
fn a_keyword_tier_rule_keeps_the_base_field_constraints() {
    refused_at(
        r#"{"keyword_tier_rules": [{}]}"#,
        "keyword_tier_rules.0.keywords",
    );
    refused_at(
        r#"{"keyword_tier_rules": {"tier": "SIMPLE"}}"#,
        "keyword_tier_rules",
    );
    refused_at(r#"{"keyword_tier_rules": [1]}"#, "keyword_tier_rules.0");
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": [], "tier": "SIMPLE"}]}"#,
        "keyword_tier_rules.0.keywords",
    );
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": [" "], "tier": "SIMPLE"}]}"#,
        "keyword_tier_rules.0",
    );
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": [""], "tier": "SIMPLE"}]}"#,
        "keyword_tier_rules.0",
    );
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": [1], "tier": "SIMPLE"}]}"#,
        "keyword_tier_rules.0.keywords.0",
    );
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": ["a"]}]}"#,
        "keyword_tier_rules.0.tier",
    );
    refused_at(
        r#"{"keyword_tier_rules": [{"keywords": ["a"], "tier": 1}]}"#,
        "keyword_tier_rules.0.tier",
    );
    accepted(r#"{"keyword_tier_rules": [{"keywords": [" a ", ""], "tier": "SIMPLE"}]}"#);
}

// ReminderMarkerPair: both strings declared, and a pair neither blank nor equal once lowered
#[test]
fn a_reminder_marker_pair_keeps_the_base_field_constraints() {
    refused_at(r#"{"reminder_markers": []}"#, "reminder_markers");
    refused_at(r#"{"reminder_markers": {}}"#, "reminder_markers");
    refused_at(r#"{"reminder_markers": [1]}"#, "reminder_markers.0");
    refused_at(
        r#"{"reminder_markers": [{"open": "<<", "close": "<<"}]}"#,
        "reminder_markers.0",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": " << ", "close": "<<"}]}"#,
        "reminder_markers.0",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": "<A>", "close": "<a>"}]}"#,
        "reminder_markers.0",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": "", "close": ">>"}]}"#,
        "reminder_markers.0",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": "<<", "close": " "}]}"#,
        "reminder_markers.0",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": "<<"}]}"#,
        "reminder_markers.0.close",
    );
    refused_at(
        r#"{"reminder_markers": [{"open": 1, "close": ">>"}]}"#,
        "reminder_markers.0.open",
    );
    accepted(
        r#"{"reminder_markers": [{"open": "<system-reminder>", "close": "</system-reminder>"}]}"#,
    );
    accepted(r#"{"reminder_markers": [{"open": " <a> ", "close": "</A>"}]}"#);
}

// ContextCompactionConfig: extra=forbid, model and max_tokens
#[test]
fn a_context_compaction_config_keeps_the_base_field_constraints() {
    refused_at(
        r#"{"context_compaction": {"max_tokens": 100}}"#,
        "context_compaction.max_tokens",
    );
    refused_at(
        r#"{"context_compaction": {"max_tokens": 511}}"#,
        "context_compaction.max_tokens",
    );
    refused_at(
        r#"{"context_compaction": {"max_tokens": 512.5}}"#,
        "context_compaction.max_tokens",
    );
    refused_at(
        r#"{"context_compaction": {"max_tokens": "512"}}"#,
        "context_compaction.max_tokens",
    );
    refused_at(
        r#"{"context_compaction": {"model": ""}}"#,
        "context_compaction.model",
    );
    refused_at(
        r#"{"context_compaction": {"model": 1}}"#,
        "context_compaction.model",
    );
    refused_at(
        r#"{"context_compaction": {"mystery": 1}}"#,
        "context_compaction.mystery",
    );
    accepted(r#"{"context_compaction": {"max_tokens": 512}}"#);
    accepted(r#"{"context_compaction": {"model": "compactor"}}"#);
    accepted(r#"{"context_compaction": false}"#);
    accepted(r#"{"context_compaction": null}"#);
}

// ContextCompactionConfig: trigger_ratio and timeout_seconds, both exclusive bounds
#[test]
fn a_context_compaction_config_keeps_the_ratio_and_timeout_bounds() {
    refused_at(
        r#"{"context_compaction": {"trigger_ratio": 0}}"#,
        "context_compaction.trigger_ratio",
    );
    refused_at(
        r#"{"context_compaction": {"trigger_ratio": 1}}"#,
        "context_compaction.trigger_ratio",
    );
    refused_at(
        r#"{"context_compaction": {"trigger_ratio": 1.5}}"#,
        "context_compaction.trigger_ratio",
    );
    refused_at(
        r#"{"context_compaction": {"timeout_seconds": 0}}"#,
        "context_compaction.timeout_seconds",
    );
    refused_at(
        r#"{"context_compaction": {"timeout_seconds": -1}}"#,
        "context_compaction.timeout_seconds",
    );
    accepted(r#"{"context_compaction": {"trigger_ratio": 0.5}}"#);
    accepted(r#"{"context_compaction": {"timeout_seconds": 1.5}}"#);
}

// TierDefinition: a required name, and a description unless the name is a built-in tier
#[test]
fn a_tier_definition_keeps_the_base_field_constraints() {
    refused_at(
        r#"{"tier_definitions": [{"description": "x"}]}"#,
        "tier_definitions.0.name",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": 1}]}"#,
        "tier_definitions.0.name",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": ""}]}"#,
        "tier_definitions.0",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": "  ", "description": "x"}]}"#,
        "tier_definitions.0",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": "NEW_TIER"}]}"#,
        "tier_definitions.0",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": "NEW_TIER", "description": ""}]}"#,
        "tier_definitions.0",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": "NEW\nTIER", "description": "x"}]}"#,
        "tier_definitions.0",
    );
    refused_at(
        r#"{"tier_definitions": [{"name": "NEW_TIER", "description": "a\rb"}]}"#,
        "tier_definitions.0",
    );
    refused_at(r#"{"tier_definitions": [1]}"#, "tier_definitions.0");
    refused_at(r#"{"tier_definitions": {}}"#, "tier_definitions");
    accepted(r#"{"tier_definitions": [{"name": "SIMPLE"}]}"#);
    accepted(r#"{"tier_definitions": [{"name": " simple "}]}"#);
    accepted(r#"{"tier_definitions": [{"name": "NEW_TIER", "description": "desc"}]}"#);
}

#[test]
fn a_tier_definition_at_the_character_limits_is_accepted() {
    let name = "a".repeat(64);
    let description = "b".repeat(500);
    let raw = format!(
        r#"{{"tier_definitions": [{{"name": "{name}", "description": "{description}"}}]}}"#
    );
    accepted(&raw);
}

#[test]
fn a_tier_definition_above_the_character_limits_is_refused() {
    let name = "a".repeat(65);
    let raw = format!(r#"{{"tier_definitions": [{{"name": "{name}", "description": "x"}}]}}"#);
    refused_at(&raw, "tier_definitions.0");
    let description = "b".repeat(501);
    let over_long = format!(
        r#"{{"tier_definitions": [{{"name": "NEW_TIER", "description": "{description}"}}]}}"#
    );
    refused_at(&over_long, "tier_definitions.0");
}
