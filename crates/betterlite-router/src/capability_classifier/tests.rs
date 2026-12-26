#![cfg(test)]

use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{MessageContent, Role};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::capability_classifier::decision::{Forecasts, with_classifier_forecast};
use crate::capability_classifier::outcome::CAPABILITY_FALLBACK_SIGNAL;
use crate::capability_classifier::service::CapabilityRequest;
use crate::capability_forecast::config::ResponseFormat;
use crate::capability_forecast::prompt::{response_format, system_prompt};
use crate::capability_forecast::verdict::{Boundary, Rule};
use crate::classifier_context::payload::DELEGATED_TASK_TEXT;
use crate::complexity_scoring::decision::{RoutingDecision, RoutingDecisionCause};
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::outcome::CIRCUIT_OPEN_SIGNAL;

use self::support::{
    COOLDOWN_SECONDS, Fixture, JUDGE_MODEL, Reply, attribution_kwargs, harness, image_message,
    message, object, request, verdict,
};

mod boundaries;
mod decisions;
mod support;

fn format_json(mode: ResponseFormat) -> Json {
    serde_json::from_value(
        serde_json::to_value(response_format(mode)).expect("the response format serializes"),
    )
    .expect("the response format is valid JSON")
}

#[derive(Clone, Copy)]
enum Behavior {
    SupportedAboveThresholdSelectsEfficient,
    BelowThresholdSelectsCapable,
    UncertainStepRaisesThreshold,
    UnsupportedTwoStepsFallToCapable,
    CalibrationMovesSelection,
    MalformedVerdictFallsBackToCapable,
    UnknownRuleFallsBack,
    TimeoutFallsBackAndOpensCircuit,
    ProviderFailureKeepsCircuitClosed,
    EncryptedTaskUsesTheResponsesPayload,
    ImagesReplaceTheLastTaskTurn,
    FollowUpBecomesTheSecondTaskTurn,
    ReasoningEffortReachesProvider,
    SystemPromptIsThePackagedCard,
    JsonObjectModeUsesItsOwnCard,
    RequestContextReachesTheCall,
    RuleSpelling(&'static str, &'static str),
}

#[rstest]
#[case::supported_above_threshold_selects_efficient(
    Behavior::SupportedAboveThresholdSelectsEfficient
)]
#[case::below_threshold_selects_capable(Behavior::BelowThresholdSelectsCapable)]
#[case::uncertain_step_raises_threshold(Behavior::UncertainStepRaisesThreshold)]
#[case::unsupported_two_steps_fall_to_capable(Behavior::UnsupportedTwoStepsFallToCapable)]
#[case::calibration_moves_selection(Behavior::CalibrationMovesSelection)]
#[case::malformed_verdict_falls_back_to_capable(Behavior::MalformedVerdictFallsBackToCapable)]
#[case::unknown_rule_falls_back(Behavior::UnknownRuleFallsBack)]
#[case::timeout_falls_back_and_opens_circuit(Behavior::TimeoutFallsBackAndOpensCircuit)]
#[case::provider_failure_keeps_circuit_closed(Behavior::ProviderFailureKeepsCircuitClosed)]
#[case::encrypted_task_uses_the_responses_payload(Behavior::EncryptedTaskUsesTheResponsesPayload)]
#[case::images_replace_the_last_task_turn(Behavior::ImagesReplaceTheLastTaskTurn)]
#[case::follow_up_becomes_the_second_task_turn(Behavior::FollowUpBecomesTheSecondTaskTurn)]
#[case::reasoning_effort_reaches_provider(Behavior::ReasoningEffortReachesProvider)]
#[case::system_prompt_is_the_packaged_card(Behavior::SystemPromptIsThePackagedCard)]
#[case::json_object_mode_uses_its_own_card(Behavior::JsonObjectModeUsesItsOwnCard)]
#[case::request_context_reaches_the_call(Behavior::RequestContextReachesTheCall)]
#[case::sup1_spelling(Behavior::RuleSpelling("SUP-1", "supported"))]
#[case::sup2_spelling(Behavior::RuleSpelling("SUP-2", "supported"))]
#[case::sup3_spelling(Behavior::RuleSpelling("SUP-3", "supported"))]
#[case::sup4_spelling(Behavior::RuleSpelling("SUP-4", "supported"))]
#[case::sup5_spelling(Behavior::RuleSpelling("SUP-5", "supported"))]
#[case::unc1_spelling(Behavior::RuleSpelling("UNC-1", "uncertain"))]
#[case::unc2_spelling(Behavior::RuleSpelling("UNC-2", "uncertain"))]
#[case::lim1_spelling(Behavior::RuleSpelling("LIM-1", "unsupported"))]
#[case::lim2_spelling(Behavior::RuleSpelling("LIM-2", "unsupported"))]
#[case::none_spelling(Behavior::RuleSpelling("none", "unmatched"))]
#[tokio::test]
async fn capability_classifier_behaviors(#[case] behavior: Behavior) {
    match behavior {
        Behavior::SupportedAboveThresholdSelectsEfficient => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict(
                    "quote the ticket text",
                    "SUP-1",
                    "supported",
                    "0.9",
                    Some("0.0012"),
                )],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
            assert_eq!(
                classification.signals,
                vec![
                    "capability-boundary:supported".to_owned(),
                    "capability-rule:SUP-1".to_owned()
                ]
            );
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            assert_eq!(
                classification.classifier_cost,
                Some("0.0012".parse::<Decimal>().unwrap())
            );
            let forecast = classification.forecast.expect("a forecast");
            assert_eq!(forecast.verdict.crux, "quote the ticket text");
            assert_eq!(forecast.verdict.primary_rule, Rule::Sup1);
            assert_eq!(forecast.verdict.capability_boundary, Boundary::Supported);
            assert_eq!(forecast.verdict.p_solve.to_bits(), 0.9_f64.to_bits());
            assert_eq!(forecast.threshold.to_bits(), 0.5_f64.to_bits());
            assert_eq!(forecast.p_solve.to_bits(), 0.9_f64.to_bits());
            assert_eq!(forecast.calibration_version, None);
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::BelowThresholdSelectsCapable => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("small edit", "SUP-2", "supported", "0.4", None)],
            );
            let classification = service
                .classify(&request("small edit", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::UncertainStepRaisesThreshold => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_step(0.25),
                vec![verdict(
                    "the boundary is unclear",
                    "UNC-1",
                    "uncertain",
                    "0.74",
                    None,
                )],
            );
            let classification = service
                .classify(&request("unclear task", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            let forecast = classification.forecast.expect("a forecast");
            assert_eq!(forecast.threshold.to_bits(), 0.75_f64.to_bits());
        }
        Behavior::UnsupportedTwoStepsFallToCapable => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_step(0.25),
                vec![verdict(
                    "not solvable here",
                    "LIM-1",
                    "unsupported",
                    "0.99",
                    None,
                )],
            );
            let classification = service
                .classify(&request("train the model", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            let forecast = classification.forecast.expect("a forecast");
            assert_eq!(forecast.threshold.to_bits(), 1.0_f64.to_bits());
        }
        Behavior::CalibrationMovesSelection => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_calibration("held-out-v1", 4.0, 2.0),
                vec![verdict("a small edit", "SUP-3", "supported", "0.4", None)],
            );
            let classification = service
                .classify(&request("a small edit", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
            let forecast = classification.forecast.expect("a forecast");
            assert_eq!(forecast.calibration_version.as_deref(), Some("held-out-v1"));
            assert_eq!(forecast.verdict.p_solve.to_bits(), 0.4_f64.to_bits());
            assert!(forecast.p_solve > 0.5_f64);
            assert!(forecast.p_solve < 1.0_f64);
        }
        Behavior::MalformedVerdictFallsBackToCapable => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![Reply::Verdict {
                    content: "not a verdict".to_owned(),
                    cost: Some("0.0012"),
                }],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(
                classification.signals,
                vec![CAPABILITY_FALLBACK_SIGNAL.to_owned()]
            );
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifierFallback
            );
            assert_eq!(classification.classifier_cost, None);
            assert_eq!(classification.forecast, None);
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::UnknownRuleFallsBack => {
            let (service, _completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a guess", "SUP-9", "supported", "0.9", None)],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifierFallback
            );
            assert_eq!(
                classification.signals,
                vec![CAPABILITY_FALLBACK_SIGNAL.to_owned()]
            );
        }
        Behavior::TimeoutFallsBackAndOpensCircuit => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Timeout,
                    verdict("a small edit", "SUP-1", "supported", "0.9", None),
                ],
            );
            let first = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                first.cause,
                RoutingDecisionCause::CapabilityClassifierFallback
            );
            assert_eq!(first.signals, vec![CAPABILITY_FALLBACK_SIGNAL.to_owned()]);
            let denied = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                denied.signals,
                vec![
                    CAPABILITY_FALLBACK_SIGNAL.to_owned(),
                    CIRCUIT_OPEN_SIGNAL.to_owned()
                ]
            );
            assert_eq!(denied.tier, Tier::BuiltIn(ComplexityTier::Complex));
            assert_eq!(completion.call_count(), 1);
        }
        Behavior::ProviderFailureKeepsCircuitClosed => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Failed,
                    verdict("a small edit", "SUP-1", "supported", "0.9", None),
                ],
            );
            let first = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                first.cause,
                RoutingDecisionCause::CapabilityClassifierFallback
            );
            let second = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(second.cause, RoutingDecisionCause::CapabilityClassifier);
            assert_eq!(second.tier, Tier::BuiltIn(ComplexityTier::Simple));
            assert_eq!(completion.call_count(), 2);
        }
        Behavior::EncryptedTaskUsesTheResponsesPayload => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let task: Json = serde_json::from_str(
                "{\"type\":\"agent_message\",\"id\":\"item-1\",\"content\":[{\"type\":\"input_text\",\"text\":\"hello\"}]}",
            )
            .expect("the encrypted task");
            let encrypted = CapabilityRequest {
                prompt: "hello",
                request_kwargs: None,
                messages: &[],
                markers: &[],
                encrypted_task: Some(&task),
            };
            let classification = service.classify(&encrypted).await.unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(call.messages.len(), 2);
            assert_eq!(
                call.messages[1].content,
                Some(MessageContent::Text(DELEGATED_TASK_TEXT.to_owned()))
            );
            let native = call.native.expect("the Responses payload");
            assert!(!native.store);
            assert!(native.require_encrypted_task_support);
            assert_eq!(native.input.last(), Some(&task));
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("max_output_tokens"),
                Some(&Json::Number(Number::from(512_u32)))
            );
            assert!(!body.contains_key("max_tokens"));
        }
        Behavior::ImagesReplaceTheLastTaskTurn => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_vision(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let url = "data:image/png;base64,AAAA";
            let messages = [message(Role::User, "add a retry loop"), image_message(url)];
            let classification = service
                .classify(&request("add a retry loop", &messages, None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(call.messages.len(), 2);
            let Some(MessageContent::Parts(parts)) = call.messages[1].content.as_ref() else {
                panic!("the newest task turn must carry the inline image");
            };
            let kinds: Vec<&str> = parts.iter().map(|part| part.kind.as_str()).collect();
            assert_eq!(kinds, vec!["text", "image_url"]);
            assert_eq!(
                parts[0].fields.get("text").and_then(|value| value.as_str()),
                Some("add a retry loop")
            );
        }
        Behavior::FollowUpBecomesTheSecondTaskTurn => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let messages = [
                message(Role::User, "first task"),
                message(Role::Assistant, "ok"),
                message(Role::User, "second task"),
            ];
            let classification = service
                .classify(&request("unused prompt", &messages, None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(call.messages.len(), 3);
            assert_eq!(call.messages[0].role, Role::System);
            assert_eq!(
                call.messages[1].content,
                Some(MessageContent::Text("first task".to_owned()))
            );
            assert_eq!(
                call.messages[2].content,
                Some(MessageContent::Text("second task".to_owned()))
            );
        }
        Behavior::ReasoningEffortReachesProvider => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_effort(section::ReasoningEffort::High),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(call.reasoning_effort.as_deref(), Some("high"));
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("reasoning_effort"),
                Some(&Json::Text("high".to_owned()))
            );
        }
        Behavior::SystemPromptIsThePackagedCard => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(call.model, JUDGE_MODEL);
            assert_eq!(call.messages[0].role, Role::System);
            assert_eq!(
                call.messages[0].content,
                Some(MessageContent::Text(
                    system_prompt(ResponseFormat::JsonSchema).expect("the packaged card")
                ))
            );
            assert_eq!(call.response_format, ResponseFormat::JsonSchema);
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("response_format"),
                Some(&format_json(ResponseFormat::JsonSchema))
            );
            assert_eq!(call.max_output_tokens, 512);
        }
        Behavior::JsonObjectModeUsesItsOwnCard => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_mode(ResponseFormat::JsonObject),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(
                call.messages[0].content,
                Some(MessageContent::Text(
                    system_prompt(ResponseFormat::JsonObject).expect("the object-mode card")
                ))
            );
            assert_eq!(call.response_format, ResponseFormat::JsonObject);
            let proxy = object(&call.proxy_server_request);
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(
                body.get("response_format"),
                Some(&format_json(ResponseFormat::JsonObject))
            );
        }
        Behavior::RequestContextReachesTheCall => {
            let (service, completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let kwargs = attribution_kwargs();
            let classification = service
                .classify(&request("summarise the ticket queue", &[], Some(&kwargs)))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            let call = completion.last_call();
            assert_eq!(
                call.metadata.get("internal_call_origin"),
                Some(&Json::Text("autorouter_classifier".to_owned()))
            );
            assert_eq!(
                call.metadata.get("user_api_key"),
                Some(&Json::Text("sk-caller-key".to_owned()))
            );
            assert_eq!(
                call.session.get("litellm_session_id"),
                Some(&Json::Text("session-7".to_owned()))
            );
            assert_eq!(call.turn_off_message_logging, Some(true));
            let proxy = object(&call.proxy_server_request);
            let masked = object(
                proxy
                    .get("originating_request_masked")
                    .expect("a masked parent request"),
            );
            assert_eq!(
                masked.get("api_key"),
                Some(&Json::Text("REDACTED".to_owned()))
            );
            assert_eq!(
                masked.get("model"),
                Some(&Json::Text(JUDGE_MODEL.to_owned()))
            );
            let body = object(proxy.get("body").expect("the classifier body"));
            assert_eq!(body.get("model"), Some(&Json::Text(JUDGE_MODEL.to_owned())));
            assert_eq!(
                body.get("max_tokens"),
                Some(&Json::Number(Number::from(512_u32)))
            );
            assert!(body.contains_key("messages"));
            assert!(body.contains_key("response_format"));
        }
        Behavior::RuleSpelling(rule, boundary) => {
            let (service, _completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict(
                    "quote the ticket text",
                    rule,
                    boundary,
                    "0.9",
                    None,
                )],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            assert_eq!(
                classification.signals,
                vec![
                    format!("capability-boundary:{boundary}"),
                    format!("capability-rule:{rule}"),
                ]
            );
            let forecasts = Forecasts {
                heuristic_v2_forecast: None,
                jev_verdict: None,
                llm_v2_forecast: None,
                capability_forecast: classification.forecast,
            };
            let enriched = with_classifier_forecast(RoutingDecision::new(), &forecasts).unwrap();
            assert_eq!(
                enriched.get("classifier_primary_rule"),
                Some(&Json::Text(rule.to_owned()))
            );
            assert_eq!(
                enriched.get("classifier_capability_boundary"),
                Some(&Json::Text(boundary.to_owned()))
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn capability_limit_in_chat_body() {
    let (service, completion, _clock) = harness(
        &Fixture::new().with_mode(ResponseFormat::JsonObject),
        vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
    );
    let _classification = service.classify(&request("edit", &[], None)).await.unwrap();
    let call = completion.last_call();
    let proxy = object(&call.proxy_server_request);
    let body = object(proxy.get("body").unwrap());
    assert_eq!(
        body.get("max_tokens"),
        Some(&Json::Number(Number::from(call.max_output_tokens)))
    );
    assert!(!body.contains_key("max_output_tokens"));
    assert_eq!(
        body.get("response_format"),
        Some(&format_json(ResponseFormat::JsonObject))
    );
}
