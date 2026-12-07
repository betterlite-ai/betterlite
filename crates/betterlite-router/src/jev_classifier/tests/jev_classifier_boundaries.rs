#![cfg(test)]

use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_config::sections::jev_classifier as section;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::TokenCount;
use betterlite_models::decisions::systemone::{DecisionAnswer, DecisionsResponse, DecisionsUsage};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use tokio::time::{sleep, timeout};

use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::call::RequestKwargs;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::call::{CLASSIFIER_CALL_ORIGIN, INTERNAL_CALL_ORIGIN_KEY};
use crate::tier_definitions::checks::ClassifierFallback;

use super::super::cost::jev_classifier_cost;
use super::super::dispatch::{deployment_verdict, dispatch, http_call};
use super::super::logging::{JevLogError, JevLogRecord};
use super::super::settings::{
    DEFAULT_API_BASE, DEFAULT_JEV_INSTRUCTIONS, Settings, SettingsError, SettingsInputs, Transport,
};
use super::super::transport::{JevCall, JevReply, JevTransport, JevTransportError};
use super::super::verdict::criteria;
use super::super::wire::{
    JevChoiceQuestion, JevSystemOneRequest, MAX_VERDICT_BYTES, VerdictError, build_jev_request,
    parse_verdict,
};
use super::{
    PROMPT, catalog, custom_tiers, request, section_config, settings, tiers, verdict_body,
};

fn answer_body(confidence: &str, probability: &str) -> Vec<u8> {
    let mut body = String::from(
        "{\"answers\":{\"tier\":{\"type\":\"choice\",\"choice\":\"SIMPLE\",\"probabilities\":{\"SIMPLE\":",
    );
    body.push_str(probability);
    body.push_str("},\"confidence\":");
    body.push_str(confidence);
    body.push_str("}}}");
    body.into_bytes()
}

fn jev_body() -> JevSystemOneRequest {
    build_jev_request(
        "ask",
        Some("be terse"),
        "jev-latest",
        "tier it",
        criteria(&tiers(&[])),
    )
}

fn http_reply(body: &str, status: u16) -> super::super::transport::JevHttpReply {
    super::super::transport::JevHttpReply {
        status,
        body: body.as_bytes().to_vec(),
        url: "https://typesafe.test/v1/systemone".to_owned(),
    }
}

fn resolve(
    classifier: &section::Config,
    key: Option<&SecretString>,
    base: Option<&str>,
) -> Result<Settings, SettingsError> {
    let tier_set = tiers(&["SIMPLE"]);
    Settings::resolve(&SettingsInputs {
        classifier,
        tiers: &tier_set,
        classifier_fallback: ClassifierFallback::Heuristic,
        context: ContextSettings::default(),
        typesafe_api_key: key,
        typesafe_api_base: base,
    })
}

#[test]
fn the_parser_bound_and_endpoint_defaults_are_the_declared_values() {
    assert_eq!(MAX_VERDICT_BYTES, 0x0010_0000);
    assert_eq!(DEFAULT_API_BASE, "https://api.typesafe.ai");
    assert!(DEFAULT_JEV_INSTRUCTIONS.starts_with("Pick the cheapest tier"));
}

#[test]
fn the_verdict_byte_bound_counts_bytes_and_includes_the_limit() {
    let body = verdict_body("SIMPLE", 0.5_f64, &[("SIMPLE", 0.5_f64)], None, None);
    let mut padded = String::from_utf8(body).unwrap();
    padded.push_str(&" ".repeat(MAX_VERDICT_BYTES - padded.len()));
    assert_eq!(padded.len(), MAX_VERDICT_BYTES);
    let accepted = parse_verdict(padded.as_bytes()).unwrap();
    assert_eq!(accepted.answers.len(), 1);
    padded.push(' ');
    match parse_verdict(padded.as_bytes()).unwrap_err() {
        VerdictError::TooLarge { size, limit } => {
            assert_eq!(size, MAX_VERDICT_BYTES + 1);
            assert_eq!(limit, MAX_VERDICT_BYTES);
        }
        other @ (VerdictError::InvalidJson { .. } | VerdictError::InvalidField { .. }) => {
            panic!("expected TooLarge, got {other:?}")
        }
    }
}

#[test]
fn bytes_over_the_bound_are_refused_before_they_are_decoded() {
    let oversized = vec![b' '; MAX_VERDICT_BYTES + 1];
    match parse_verdict(&oversized).unwrap_err() {
        VerdictError::TooLarge { size, limit } => {
            assert_eq!(size, MAX_VERDICT_BYTES + 1);
            assert_eq!(limit, MAX_VERDICT_BYTES);
        }
        other @ (VerdictError::InvalidJson { .. } | VerdictError::InvalidField { .. }) => {
            panic!("expected TooLarge, got {other:?}")
        }
    }
}

#[test]
fn bytes_that_are_not_json_name_the_json_error() {
    match parse_verdict(b"{not json").unwrap_err() {
        VerdictError::InvalidJson { source } => assert!(source.is_syntax()),
        other @ (VerdictError::TooLarge { .. } | VerdictError::InvalidField { .. }) => {
            panic!("expected InvalidJson, got {other:?}")
        }
    }
}

#[rstest]
#[case("1.5", "0.5")]
#[case("-0.1", "0.5")]
#[case("1.0000001", "0.5")]
#[case("0.5", "1.1")]
#[case("0.5", "-0.1")]
#[case("0.5", "1.0000001")]
fn a_confidence_or_probability_outside_the_unit_interval_is_rejected(
    #[case] confidence: &str,
    #[case] probability: &str,
) {
    match parse_verdict(&answer_body(confidence, probability)).unwrap_err() {
        VerdictError::InvalidField { field } => assert_eq!(field, "answers"),
        other @ (VerdictError::TooLarge { .. } | VerdictError::InvalidJson { .. }) => {
            panic!("expected InvalidField, got {other:?}")
        }
    }
}

#[rstest]
#[case("1.0", "1.0")]
#[case("0.0", "0.0")]
#[case("0.9999999", "0.9999999")]
fn confidence_and_probabilities_inside_the_interval_are_kept(
    #[case] confidence: &str,
    #[case] probability: &str,
) {
    let response = parse_verdict(&answer_body(confidence, probability)).unwrap();
    let answer = response.answers.get("tier").unwrap();
    assert_eq!(
        answer.confidence.to_bits(),
        confidence.parse::<f64>().unwrap().to_bits()
    );
    assert_eq!(
        answer.probabilities.get("SIMPLE"),
        Some(&probability.parse::<f64>().unwrap())
    );
}

#[rstest]
#[case("1e400")]
#[case("-1e400")]
fn a_classifier_cost_outside_the_decimal_range_is_invalid_json(#[case] cost: &str) {
    let body = format!("{{\"answers\":{{}},\"classifier_cost\":{cost}}}");
    match parse_verdict(body.as_bytes()).unwrap_err() {
        VerdictError::InvalidJson { .. } => {}
        other @ (VerdictError::TooLarge { .. } | VerdictError::InvalidField { .. }) => {
            panic!("expected InvalidJson, got {other:?}")
        }
    }
}

#[rstest]
#[case("0.25", "0.25")]
#[case("-0.5", "-0.5")]
#[case("0", "0")]
fn a_finite_classifier_cost_is_kept(#[case] cost: &str, #[case] expected: &str) {
    let body = format!("{{\"answers\":{{}},\"classifier_cost\":{cost}}}");
    assert_eq!(
        parse_verdict(body.as_bytes()).unwrap().classifier_cost,
        Some(expected.parse::<Decimal>().unwrap())
    );
}

#[test]
fn a_null_classifier_cost_keeps_its_absence() {
    let response = parse_verdict(br#"{"answers":{},"classifier_cost":null}"#).unwrap();
    assert_eq!(response.classifier_cost, None);
}

#[test]
fn usage_counts_are_strict_integers() {
    assert_eq!(parse_verdict(br#"{"answers":{}}"#).unwrap().usage, None);
    assert_eq!(
        parse_verdict(br#"{"answers":{},"usage":null}"#)
            .unwrap()
            .usage,
        None
    );
    assert_eq!(
        parse_verdict(br#"{"answers":{},"usage":{}}"#)
            .unwrap()
            .usage,
        Some(super::super::wire::JevUsage::default())
    );
    assert_eq!(
        parse_verdict(br#"{"answers":{},"usage":{"input_tokens":3,"output_tokens":4}}"#)
            .unwrap()
            .usage
            .map(|usage| (usage.input_tokens, usage.output_tokens)),
        Some((3, 4))
    );
    let _negative = parse_verdict(br#"{"answers":{},"usage":{"input_tokens":-1}}"#).unwrap_err();
    let _fractional = parse_verdict(br#"{"answers":{},"usage":{"input_tokens":1.5}}"#).unwrap_err();
}

#[test]
fn the_answers_field_is_required() {
    let _missing = parse_verdict(br#"{"model":"jev-latest"}"#).unwrap_err();
}

#[test]
fn build_jev_request_folds_a_system_prompt_into_the_state() {
    let criteria_map = IndexMap::from([("SIMPLE".to_owned(), "small".to_owned())]);
    let request_body = build_jev_request(
        "ask",
        Some("be terse"),
        "jev-latest",
        "tier it",
        criteria_map,
    );
    assert_eq!(
        request_body.state,
        "System prompt:\nbe terse\n\nRequest:\nask"
    );
    assert_eq!(request_body.model, "jev-latest");
    assert_eq!(request_body.questions.len(), 1);
    let question = request_body.questions.get("tier").unwrap();
    assert_eq!(question.instructions, "tier it");
    assert_eq!(
        question.criteria.get("SIMPLE").map(String::as_str),
        Some("small")
    );
    let encoded = serde_json::to_string(question).unwrap();
    assert!(encoded.contains("\"type\":\"choice\""));
}

#[test]
fn a_request_without_a_system_prompt_sends_the_prompt_alone() {
    let request_body = build_jev_request("ask", None, "jev-latest", "tier it", IndexMap::new());
    assert_eq!(request_body.state, "ask");
}

#[test]
fn a_question_without_a_type_reads_as_a_choice_question() {
    let question: JevChoiceQuestion =
        serde_json::from_str(r#"{"instructions":"tier it","criteria":{"A":"a"}}"#).unwrap();
    assert_eq!(question.kind, super::super::wire::ChoiceType::Choice);
}

#[rstest]
#[case(
    "NON_REASONING",
    "Relaying, reformatting, or extracting stated information without judgment"
)]
#[case(
    "SIMPLE",
    "Greetings, chitchat, or short factual lookups with known answers"
)]
#[case(
    "MEDIUM",
    "Everyday requests needing explanation, light reasoning, or minor technical work"
)]
#[case(
    "COMPLEX",
    "Non-trivial code, architecture, multi-step work, or specialized domain depth"
)]
#[case(
    "REASONING",
    "Open-ended analysis, proofs, tradeoffs, or tasks requiring careful thought"
)]
fn the_built_in_criteria_texts_are_pinned(#[case] name: &str, #[case] text: &str) {
    let mut tier_set = tiers(&[]);
    tier_set.non_reasoning = true;
    let rubric = criteria(&tier_set);
    assert_eq!(rubric.get(name).map(String::as_str), Some(text));
}

#[test]
fn a_display_label_replaces_the_tier_name_in_the_rubric() {
    let mut tier_set = tiers(&[]);
    tier_set
        .labels
        .insert(ComplexityTier::Medium, "balanced".to_owned());
    let rubric = criteria(&tier_set);
    assert_eq!(
        rubric.get("balanced").map(String::as_str),
        Some("Everyday requests needing explanation, light reasoning, or minor technical work")
    );
    assert!(!rubric.contains_key("MEDIUM"));
}

#[test]
fn custom_definitions_use_their_description_then_a_built_in_then_their_name() {
    let tier_set = custom_tiers(&[
        ("budget", Some("Cheap requests")),
        ("premium", None),
        ("simple", None),
    ]);
    let rubric = criteria(&tier_set);
    assert_eq!(
        rubric.get("budget").map(String::as_str),
        Some("Cheap requests")
    );
    assert_eq!(rubric.get("premium").map(String::as_str), Some("premium"));
    assert_eq!(
        rubric.get("simple").map(String::as_str),
        Some("Greetings, chitchat, or short factual lookups with known answers")
    );
}

#[rstest]
#[case("SIMPLE")]
#[case("simple")]
#[case(" Simple ")]
#[case(" simple ")]
fn the_verdict_label_selects_its_tier_ignoring_case_and_space(#[case] label: &str) {
    assert_eq!(
        tiers(&["SIMPLE"]).resolve_classified_tier(label),
        Some(Tier::BuiltIn(ComplexityTier::Simple))
    );
}

#[test]
fn a_custom_label_selects_its_definition_ignoring_case() {
    assert_eq!(
        custom_tiers(&[("budget", None)]).resolve_classified_tier("BUDGET"),
        Some(Tier::Named("budget".to_owned()))
    );
}

#[test]
fn the_settings_defaults_are_the_pinned_declaration_values() {
    let mut classifier = section_config();
    classifier.instructions = None;
    let resolved = resolve(&classifier, None, None).unwrap();
    assert_eq!(resolved.model, "jev-latest");
    assert_eq!(resolved.instructions, DEFAULT_JEV_INSTRUCTIONS);
    assert_eq!(resolved.timeout, Duration::from_millis(3000));
    assert_eq!(resolved.circuit_cooldown_seconds, Some(30.0_f64));
    let Transport::Http { api_base, api_key } = resolved.transport else {
        panic!("the direct branch is the default");
    };
    assert_eq!(api_base, "https://typesafe.test");
    assert_eq!(api_key.expose_secret(), "sk-config");
}

#[test]
fn a_disabled_breaker_removes_the_cooldown() {
    let mut classifier = section_config();
    classifier.circuit_breaker_enabled = false;
    let resolved = resolve(&classifier, None, None).unwrap();
    assert_eq!(resolved.circuit_cooldown_seconds, None);
}

#[rstest]
#[case(-1, None)]
#[case(0, Some(Duration::ZERO))]
#[case(1, Some(Duration::from_millis(1)))]
fn the_timeout_is_at_least_a_millisecond_wide(
    #[case] millis: i64,
    #[case] expected: Option<Duration>,
) {
    let mut classifier = section_config();
    classifier.timeout_ms = millis;
    match (resolve(&classifier, None, None), expected) {
        (Ok(resolved), Some(wanted)) => assert_eq!(resolved.timeout, wanted),
        (Err(error), None) => assert_eq!(error, SettingsError::InvalidTimeout),
        (other, _) => panic!("unexpected timeout resolution: {other:?}"),
    }
}

#[test]
fn a_deployment_name_chooses_the_router_deployment() {
    let mut classifier = section_config();
    classifier.deployment_name = Some("typesafe/jev-latest".to_owned());
    classifier.api_key = None;
    classifier.api_base = None;
    let resolved = resolve(&classifier, None, None).unwrap();
    let Transport::Deployment { deployment_name } = resolved.transport else {
        panic!("a deployment name must select the router deployment");
    };
    assert_eq!(deployment_name, "typesafe/jev-latest");
}

#[rstest]
#[case(true, false)]
#[case(false, true)]
fn a_deployment_name_refuses_the_direct_connection(
    #[case] with_key: bool,
    #[case] with_base: bool,
) {
    let mut classifier = section_config();
    classifier.deployment_name = Some("typesafe/jev-latest".to_owned());
    classifier.api_key = with_key.then(|| SecretString::from("sk-config"));
    classifier.api_base = with_base.then(|| "https://typesafe.test".to_owned());
    assert_eq!(
        resolve(&classifier, None, None).unwrap_err(),
        SettingsError::DeploymentWithDirect
    );
}

#[test]
fn an_explicit_base_needs_a_key_before_the_environment_is_read() {
    let mut classifier = section_config();
    classifier.api_key = None;
    classifier.api_base = Some("https://typesafe.test".to_owned());
    assert_eq!(
        resolve(&classifier, None, None).unwrap_err(),
        SettingsError::BaseRequiresKey
    );
}

#[test]
fn without_a_key_or_environment_key_the_settings_are_missing_one() {
    let mut classifier = section_config();
    classifier.api_key = None;
    classifier.api_base = None;
    assert_eq!(
        resolve(&classifier, None, None).unwrap_err(),
        SettingsError::MissingApiKey
    );
}

#[test]
fn a_key_without_a_base_falls_back_to_the_pinned_endpoint() {
    let mut classifier = section_config();
    classifier.api_base = None;
    let resolved = resolve(&classifier, None, None).unwrap();
    let Transport::Http { api_base, .. } = resolved.transport else {
        panic!("a key alone selects the direct branch");
    };
    assert_eq!(api_base, DEFAULT_API_BASE);
}

#[test]
fn the_environment_base_stands_in_when_the_config_declares_none() {
    let mut classifier = section_config();
    classifier.api_base = None;
    let resolved = resolve(&classifier, None, Some("https://env.typesafe")).unwrap();
    let Transport::Http { api_base, .. } = resolved.transport else {
        panic!("a key alone selects the direct branch");
    };
    assert_eq!(api_base, "https://env.typesafe");
}

#[test]
fn the_environment_key_stands_in_when_the_config_declares_none() {
    let mut classifier = section_config();
    classifier.api_key = None;
    classifier.api_base = None;
    let key = SecretString::from("sk-environment");
    let resolved = resolve(&classifier, Some(&key), None).unwrap();
    let Transport::Http { api_base, api_key } = resolved.transport else {
        panic!("the environment key selects the direct branch");
    };
    assert_eq!(api_key.expose_secret(), "sk-environment");
    assert_eq!(api_base, DEFAULT_API_BASE);
}

#[test]
fn explicit_values_win_over_the_environment() {
    let classifier = section_config();
    let key = SecretString::from("sk-environment");
    let resolved = resolve(&classifier, Some(&key), Some("https://env.typesafe")).unwrap();
    let Transport::Http { api_base, api_key } = resolved.transport else {
        panic!("the explicit key selects the direct branch");
    };
    assert_eq!(api_key.expose_secret(), "sk-config");
    assert_eq!(api_base, "https://typesafe.test");
}

#[test]
fn the_classifier_cost_prices_the_response_model() {
    let response = parse_verdict(&verdict_body(
        "SIMPLE",
        0.5_f64,
        &[("SIMPLE", 0.5_f64)],
        Some("jev-large"),
        Some((1_000_000, 1_000_000)),
    ))
    .unwrap();
    let catalog = catalog();
    assert_eq!(
        jev_classifier_cost(&response, "jev-latest", &catalog),
        Some(Decimal::from_str("0.3").unwrap())
    );
}

#[test]
fn an_absent_usage_has_no_cost() {
    let response = parse_verdict(&verdict_body(
        "SIMPLE",
        0.5_f64,
        &[("SIMPLE", 0.5_f64)],
        None,
        None,
    ))
    .unwrap();
    assert_eq!(
        jev_classifier_cost(&response, "jev-latest", &catalog()),
        None
    );
}

#[test]
fn an_unknown_model_has_no_cost() {
    let response = parse_verdict(&verdict_body(
        "SIMPLE",
        0.5_f64,
        &[("SIMPLE", 0.5_f64)],
        Some("jev-unknown"),
        Some((1, 1)),
    ))
    .unwrap();
    assert_eq!(
        jev_classifier_cost(&response, "jev-latest", &catalog()),
        None
    );
}

#[test]
fn a_missing_output_price_prices_only_the_input_tokens() {
    let response = parse_verdict(&verdict_body(
        "SIMPLE",
        0.5_f64,
        &[("SIMPLE", 0.5_f64)],
        Some("jev-input-only"),
        Some((1_000_000, 5_000_000)),
    ))
    .unwrap();
    assert_eq!(
        jev_classifier_cost(&response, "jev-latest", &catalog()),
        Some(Decimal::from_str("0.042").unwrap())
    );
}

#[test]
fn zero_tokens_cost_zero() {
    let response = parse_verdict(&verdict_body(
        "SIMPLE",
        0.5_f64,
        &[("SIMPLE", 0.5_f64)],
        Some("jev-large"),
        Some((0, 0)),
    ))
    .unwrap();
    assert_eq!(
        jev_classifier_cost(&response, "jev-latest", &catalog()),
        Some(Decimal::ZERO)
    );
}

#[test]
fn the_http_call_targets_systemone_with_the_bearer_key() {
    let body = jev_body();
    let key = SecretString::from("sk-config");
    let call = http_call(
        "https://typesafe.test///",
        &key,
        &body,
        Duration::from_millis(3000),
    )
    .unwrap();
    assert_eq!(call.url, "https://typesafe.test/v1/systemone");
    assert_eq!(call.authorization.expose_secret(), "Bearer sk-config");
    assert_eq!(
        serde_json::from_slice::<JevSystemOneRequest>(&call.body).unwrap(),
        body
    );
    assert_eq!(call.timeout, Duration::from_millis(3000));
}

#[test]
fn a_dispatch_without_a_parent_request_carries_only_the_origin() {
    let body = jev_body();
    let dispatched = dispatch(
        &request(PROMPT, None, None),
        &body,
        "typesafe/jev-latest",
        Duration::from_millis(5),
    )
    .unwrap();
    assert_eq!(dispatched.model, "typesafe/jev-latest");
    assert_eq!(dispatched.state, body.state);
    assert_eq!(dispatched.questions, body.questions);
    assert_eq!(dispatched.timeout, Duration::from_millis(5));
    assert_eq!(
        dispatched.metadata.get(INTERNAL_CALL_ORIGIN_KEY),
        Some(&Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()))
    );
    assert_eq!(dispatched.turn_off_message_logging, None);
    assert!(dispatched.session.is_empty());
    let Json::Object(proxy) = &dispatched.proxy_server_request else {
        panic!("the proxy request is an object");
    };
    assert_eq!(proxy.get("originating_request_masked"), Some(&Json::Null));
    let Json::Object(inner) = proxy.get("body").unwrap() else {
        panic!("the call body is an object");
    };
    assert_eq!(
        inner.get("model"),
        Some(&Json::Text("typesafe/jev-latest".to_owned()))
    );
}

fn dispatch_kwargs() -> RequestKwargs {
    let mut metadata = IndexMap::new();
    metadata.insert(
        "user_api_key".to_owned(),
        Json::Text("sk-caller-key".to_owned()),
    );
    metadata.insert(
        "user_api_key_budget_reservation".to_owned(),
        Json::Text("parent-reservation".to_owned()),
    );
    let mut body = IndexMap::new();
    body.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    let mut proxy = IndexMap::new();
    proxy.insert("body".to_owned(), Json::Object(body));
    let mut kwargs = IndexMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata));
    kwargs.insert("proxy_server_request".to_owned(), Json::Object(proxy));
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session-7".to_owned()),
    );
    kwargs.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    kwargs
}

#[test]
fn a_dispatch_carries_the_parent_attribution_and_the_masked_body() {
    let kwargs = dispatch_kwargs();
    let dispatched = dispatch(
        &request(PROMPT, Some(&kwargs), None),
        &jev_body(),
        "typesafe/jev-latest",
        Duration::from_millis(5),
    )
    .unwrap();
    assert_eq!(
        dispatched.metadata.get("user_api_key"),
        Some(&Json::Text("sk-caller-key".to_owned()))
    );
    assert_eq!(
        dispatched.metadata.get("user_api_key_budget_reservation"),
        None
    );
    assert_eq!(dispatched.turn_off_message_logging, Some(true));
    assert_eq!(
        dispatched.session.get("litellm_session_id"),
        Some(&Json::Text("session-7".to_owned()))
    );
    let Json::Object(proxy_fields) = &dispatched.proxy_server_request else {
        panic!("the proxy request is an object");
    };
    let Json::Object(masked) = proxy_fields.get("originating_request_masked").unwrap() else {
        panic!("the masked request is an object");
    };
    assert_eq!(
        masked.get("api_key"),
        Some(&Json::Text("REDACTED".to_owned()))
    );
}

fn decisions_response(choice: &str) -> DecisionsResponse {
    let mut probabilities = IndexMap::new();
    probabilities.insert(choice.to_owned(), Number::from_f64(0.9_f64).unwrap());
    let mut answers = IndexMap::new();
    answers.insert(
        "tier".to_owned(),
        DecisionAnswer::Choice {
            choice: choice.to_owned(),
            confidence: Number::from_f64(0.9_f64).unwrap(),
            probabilities,
            extra: IndexMap::new(),
        },
    );
    DecisionsResponse {
        model: Some("jev-latest".to_owned()),
        answers,
        usage: Some(DecisionsUsage {
            input_tokens: TokenCount(Number::from(3_u64)),
            output_tokens: TokenCount(Number::from(4_u64)),
            cached_tokens: TokenCount::default(),
            cache_write_tokens: TokenCount::default(),
            extra: IndexMap::new(),
        }),
        hidden_params: IndexMap::new(),
        extra: IndexMap::new(),
    }
}

#[test]
fn a_deployment_response_becomes_the_jev_response_shape() {
    let mut response = decisions_response("COMPLEX");
    response.hidden_params.insert(
        "response_cost".to_owned(),
        Json::Number(Number::from_f64(0.5_f64).unwrap()),
    );
    response.hidden_params.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("typesafe".to_owned()),
    );
    let converted = deployment_verdict(&response).expect("a valid deployment verdict");
    assert_eq!(converted.model.as_deref(), Some("jev-latest"));
    assert_eq!(
        converted
            .answers
            .get("tier")
            .map(|answer| answer.choice.as_str()),
        Some("COMPLEX")
    );
    assert_eq!(
        converted.classifier_cost,
        Some(Decimal::from_str("0.5").unwrap())
    );
    assert_eq!(converted.classifier_provider.as_deref(), Some("typesafe"));
    assert_eq!(
        converted
            .usage
            .map(|usage| (usage.input_tokens, usage.output_tokens)),
        Some((3, 4))
    );
}

#[test]
fn a_deployment_response_without_a_cost_field_has_none() {
    let converted = deployment_verdict(&decisions_response("SIMPLE")).expect("a valid verdict");
    assert_eq!(converted.classifier_cost, None);
    assert_eq!(converted.classifier_provider, None);
}

#[test]
fn a_deployment_response_whose_cost_is_not_a_number_is_refused() {
    let mut response = decisions_response("SIMPLE");
    response.hidden_params.insert(
        "response_cost".to_owned(),
        Json::Text("not-a-number".to_owned()),
    );
    assert!(deployment_verdict(&response).is_none());
}

#[test]
fn a_deployment_answer_that_is_not_a_choice_is_refused() {
    let mut response = decisions_response("SIMPLE");
    response.answers.insert(
        "tier".to_owned(),
        DecisionAnswer::Noul {
            noul: Number::from(1_u64),
            extra: IndexMap::new(),
        },
    );
    assert!(deployment_verdict(&response).is_none());
}

fn log_kwargs() -> RequestKwargs {
    let mut metadata = IndexMap::new();
    metadata.insert("team".to_owned(), Json::Text("platform".to_owned()));
    let mut litellm_metadata = IndexMap::new();
    litellm_metadata.insert("team".to_owned(), Json::Text("research".to_owned()));
    let mut kwargs = IndexMap::new();
    kwargs.insert("metadata".to_owned(), Json::Object(metadata));
    kwargs.insert(
        "litellm_metadata".to_owned(),
        Json::Object(litellm_metadata),
    );
    kwargs.insert(
        "litellm_trace_id".to_owned(),
        Json::Text("trace-9".to_owned()),
    );
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text("session-7".to_owned()),
    );
    kwargs.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    kwargs.insert("user".to_owned(), Json::Text("caller".to_owned()));
    kwargs
}

fn assert_record_identity(record: &JevLogRecord) {
    assert_eq!(record.model, "typesafe/jev-latest");
    assert_eq!(record.message_content, jev_body().state);
    assert_eq!(record.call_type, "pass_through_endpoint");
    assert_eq!(record.function_id, "jev_classifier");
    assert_eq!(record.trace_id.as_deref(), Some("trace-9"));
    assert_eq!(record.session_id.as_deref(), Some("session-7"));
    assert_eq!(record.turn_off_message_logging, Some(true));
    assert_eq!(record.user.as_deref(), Some("caller"));
    assert_eq!(record.request_body_model, "jev-latest");
}

#[test]
fn the_log_record_attaches_the_parent_attribution() {
    let kwargs = log_kwargs();
    let started_at = SystemTime::now();
    let finished_at = SystemTime::now();
    let reply = http_reply(
        r#"{"answers":{},"usage":{"input_tokens":3},"model":"jev-latest"}"#,
        200,
    );
    let record =
        JevLogRecord::new(&jev_body(), &reply, Some(&kwargs), started_at, finished_at).unwrap();
    assert_record_identity(&record);
    assert_eq!(
        record.metadata.get("team"),
        Some(&Json::Text("research".to_owned()))
    );
    assert_eq!(
        record.metadata.get(INTERNAL_CALL_ORIGIN_KEY),
        Some(&Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()))
    );
    assert_eq!(record.url_route, "https://typesafe.test/v1/systemone");
    assert_eq!(record.custom_llm_provider, "typesafe");
    assert_eq!(record.response_model.as_deref(), Some("jev-latest"));
    assert_eq!(record.status, 200);
    assert_eq!(record.started_at, started_at);
    assert_eq!(record.finished_at, finished_at);
}

#[rstest]
#[case("not json")]
#[case("[1, 2]")]
fn a_body_that_is_not_an_object_is_refused(#[case] body: &str) {
    match JevLogRecord::new(
        &jev_body(),
        &http_reply(body, 200),
        None,
        SystemTime::now(),
        SystemTime::now(),
    )
    .unwrap_err()
    {
        JevLogError::Body => {}
        other @ (JevLogError::Usage
        | JevLogError::Metadata(_)
        | JevLogError::Verdict(_)
        | JevLogError::Dispatch { .. }) => panic!("expected Body, got {other:?}"),
    }
}

#[test]
fn an_invalid_usage_is_refused() {
    let reply = http_reply(r#"{"usage":{"input_tokens":-1}}"#, 200);
    match JevLogRecord::new(
        &jev_body(),
        &reply,
        None,
        SystemTime::now(),
        SystemTime::now(),
    )
    .unwrap_err()
    {
        JevLogError::Usage => {}
        other @ (JevLogError::Body
        | JevLogError::Metadata(_)
        | JevLogError::Verdict(_)
        | JevLogError::Dispatch { .. }) => panic!("expected Usage, got {other:?}"),
    }
}

#[test]
fn an_absent_or_null_usage_is_valid() {
    let _absent = JevLogRecord::new(
        &jev_body(),
        &http_reply(r#"{"answers":{}}"#, 200),
        None,
        SystemTime::now(),
        SystemTime::now(),
    )
    .unwrap();
    let _null = JevLogRecord::new(
        &jev_body(),
        &http_reply(r#"{"answers":{},"usage":null}"#, 200),
        None,
        SystemTime::now(),
        SystemTime::now(),
    )
    .unwrap();
}

#[test]
fn non_text_attribution_fields_are_ignored() {
    let mut kwargs = IndexMap::new();
    kwargs.insert("user".to_owned(), Json::Number(Number::from(7_u64)));
    kwargs.insert("litellm_session_id".to_owned(), Json::Bool(true));
    kwargs.insert(
        "turn_off_message_logging".to_owned(),
        Json::Text("yes".to_owned()),
    );
    let reply = http_reply(r#"{"answers":{},"model":7}"#, 201);
    let record = JevLogRecord::new(
        &jev_body(),
        &reply,
        Some(&kwargs),
        SystemTime::now(),
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(record.user, None);
    assert_eq!(record.session_id, None);
    assert_eq!(record.turn_off_message_logging, None);
    assert_eq!(record.response_model, None);
    assert_eq!(record.status, 201);
}

// the first call hangs until its caller is dropped, the second answers a verdict
struct SlowThenVerdictTransport {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl JevTransport for SlowThenVerdictTransport {
    async fn call(&mut self, call: JevCall<'_>) -> Result<JevReply, JevTransportError> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        if count == 0 {
            sleep(Duration::from_secs(60)).await;
        }
        let JevCall::Http(request) = call else {
            return Err(JevTransportError::Unsupported { kind: "http" });
        };
        Ok(JevReply::Http(Box::new(
            super::super::transport::JevHttpReply {
                status: 200,
                body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
                url: request.url.clone(),
            },
        )))
    }
}

#[tokio::test]
async fn a_cancelled_call_leaves_no_verdict_and_the_circuit_closed() {
    let mut configured = settings(
        &section_config(),
        &tiers(&["SIMPLE"]),
        ClassifierFallback::Heuristic,
    );
    configured.timeout = Duration::from_secs(30);
    let clock = Arc::new(AtomicU64::new(0));
    let classifier = super::service(configured, None, clock);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut transport = SlowThenVerdictTransport {
        calls: Arc::clone(&calls),
    };
    let cancelled = timeout(
        Duration::from_millis(5),
        classifier.classify(&request(PROMPT, None, None), &mut transport),
    )
    .await;
    let _elapsed = cancelled.expect_err("the outer timeout cancels the hanging call");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let outcome = classifier
        .classify(&request(PROMPT, None, None), &mut transport)
        .await
        .unwrap();
    assert!(outcome.verdict.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
