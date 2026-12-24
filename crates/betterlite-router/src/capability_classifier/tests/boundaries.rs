#![cfg(test)]

use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_config::sections::llm_classifier as section;
use rstest::rstest;
use tokio::time::timeout;

use crate::capability_classifier::error::CapabilityError;
use crate::capability_classifier::outcome::CAPABILITY_FALLBACK_SIGNAL;
use crate::capability_classifier::validation::{
    ValidationError, validate_config, validate_prompt_policy, validate_tiers,
};
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::outcome::CIRCUIT_OPEN_SIGNAL;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::TierDefinition;

use super::support::{
    COOLDOWN_SECONDS, Fixture, Reply, capability_config, classifier_config, harness, request,
    resolve, tiers, verdict,
};

#[derive(Clone, Copy)]
enum BoundaryCase {
    ThresholdExactlyMet,
    WithinOneEpsilon,
    BeyondEpsilon,
    StepExactlyMet,
    StepBelowRaisedThreshold,
    CalibrationPushesBelowThreshold,
    RequiresCapabilityType,
    MissingCapabilityConfig,
    AllowsCapabilityAndOtherKinds,
    ValidBuiltInTiersPass,
    TierDefinitionsRejected,
    UnknownTierNamesTheActiveLadder,
    EmptyTierPoolRejected,
    CapableNotHigherRejected,
    EqualTiersRejected,
    SystemPromptRejected,
    RubricRejected,
    ClassificationPromptRejected,
    ClassificationExamplesRejected,
    FallbackOverrideRejected,
    SettingsMissingClassifierConfig,
    SettingsUnknownTier,
    CancellationPropagates,
    CancellationKeepsCircuitClosed,
    CancelledProbeReopensHalfOpen,
    SuccessfulProbeClosesCircuit,
    ConfiguredTimeoutExpires,
    NonPositiveTimeoutFallsBackBeforeTheCall,
    DroppedHalfOpenProbeReopens,
}

#[rstest]
#[case::threshold_exactly_met(BoundaryCase::ThresholdExactlyMet)]
#[case::within_one_epsilon(BoundaryCase::WithinOneEpsilon)]
#[case::beyond_epsilon(BoundaryCase::BeyondEpsilon)]
#[case::step_exactly_met(BoundaryCase::StepExactlyMet)]
#[case::step_below_raised_threshold(BoundaryCase::StepBelowRaisedThreshold)]
#[case::calibration_pushes_below_threshold(BoundaryCase::CalibrationPushesBelowThreshold)]
#[case::requires_capability_type(BoundaryCase::RequiresCapabilityType)]
#[case::missing_capability_config(BoundaryCase::MissingCapabilityConfig)]
#[case::allows_capability_and_other_kinds(BoundaryCase::AllowsCapabilityAndOtherKinds)]
#[case::valid_built_in_tiers_pass(BoundaryCase::ValidBuiltInTiersPass)]
#[case::tier_definitions_rejected(BoundaryCase::TierDefinitionsRejected)]
#[case::unknown_tier_names_the_active_ladder(BoundaryCase::UnknownTierNamesTheActiveLadder)]
#[case::empty_tier_pool_rejected(BoundaryCase::EmptyTierPoolRejected)]
#[case::capable_not_higher_rejected(BoundaryCase::CapableNotHigherRejected)]
#[case::equal_tiers_rejected(BoundaryCase::EqualTiersRejected)]
#[case::system_prompt_rejected(BoundaryCase::SystemPromptRejected)]
#[case::rubric_rejected(BoundaryCase::RubricRejected)]
#[case::classification_prompt_rejected(BoundaryCase::ClassificationPromptRejected)]
#[case::classification_examples_rejected(BoundaryCase::ClassificationExamplesRejected)]
#[case::fallback_override_rejected(BoundaryCase::FallbackOverrideRejected)]
#[case::settings_missing_classifier_config(BoundaryCase::SettingsMissingClassifierConfig)]
#[case::settings_unknown_tier(BoundaryCase::SettingsUnknownTier)]
#[case::cancellation_propagates(BoundaryCase::CancellationPropagates)]
#[case::cancellation_keeps_circuit_closed(BoundaryCase::CancellationKeepsCircuitClosed)]
#[case::cancelled_probe_reopens_half_open(BoundaryCase::CancelledProbeReopensHalfOpen)]
#[case::successful_probe_closes_circuit(BoundaryCase::SuccessfulProbeClosesCircuit)]
#[case::configured_timeout_expires(BoundaryCase::ConfiguredTimeoutExpires)]
#[case::non_positive_timeout_falls_back_before_the_call(
    BoundaryCase::NonPositiveTimeoutFallsBackBeforeTheCall
)]
#[case::dropped_half_open_probe_reopens(BoundaryCase::DroppedHalfOpenProbeReopens)]
#[tokio::test]
async fn capability_classifier_boundaries(#[case] boundary: BoundaryCase) {
    match boundary {
        BoundaryCase::ThresholdExactlyMet => {
            let (service, _completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict("a small edit", "SUP-1", "supported", "0.5", None)],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
            let forecast = classification.forecast.expect("a forecast");
            assert_eq!(forecast.p_solve.to_bits(), 0.5_f64.to_bits());
            assert_eq!(forecast.threshold.to_bits(), 0.5_f64.to_bits());
        }
        BoundaryCase::WithinOneEpsilon => {
            // just below 0.5 the spacing is 2^-54, so four steps down is exactly f64::EPSILON away
            let inside = 0.5_f64.next_down().next_down().next_down().next_down();
            let (service, _completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict(
                    "a small edit",
                    "SUP-1",
                    "supported",
                    &inside.to_string(),
                    None,
                )],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
        }
        BoundaryCase::BeyondEpsilon => {
            // one step past that edge is outside the rounding guard and selects the capable tier
            let outside = 0.5_f64
                .next_down()
                .next_down()
                .next_down()
                .next_down()
                .next_down();
            let (service, _completion, _clock) = harness(
                &Fixture::new(),
                vec![verdict(
                    "a small edit",
                    "SUP-1",
                    "supported",
                    &outside.to_string(),
                    None,
                )],
            );
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
        }
        BoundaryCase::StepExactlyMet => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_step(0.25),
                vec![verdict(
                    "the boundary is unclear",
                    "UNC-1",
                    "uncertain",
                    "0.75",
                    None,
                )],
            );
            let classification = service
                .classify(&request("unclear task", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Simple));
        }
        BoundaryCase::StepBelowRaisedThreshold => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_step(0.25),
                vec![verdict(
                    "the boundary is unclear",
                    "UNC-1",
                    "uncertain",
                    "0.5",
                    None,
                )],
            );
            let classification = service
                .classify(&request("unclear task", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
        }
        BoundaryCase::CalibrationPushesBelowThreshold => {
            let (service, _completion, _clock) = harness(
                &Fixture::new().with_calibration("held-out-v1", 1.0, -20.0),
                vec![verdict("a small edit", "SUP-3", "supported", "0.9", None)],
            );
            let classification = service
                .classify(&request("a small edit", &[], None))
                .await
                .unwrap();
            assert_eq!(classification.tier, Tier::BuiltIn(ComplexityTier::Complex));
            let forecast = classification.forecast.expect("a forecast");
            assert!(forecast.p_solve < 0.5_f64);
        }
        BoundaryCase::RequiresCapabilityType => {
            let spec = Fixture::new();
            let capability = capability_config(&spec);
            let mut classifier = classifier_config(&spec);
            classifier.classifier_type = section::ClassifierType::Llm;
            let error = validate_config(
                ClassifierKind::from(classifier.classifier_type),
                Some(&capability),
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "capability_classifier_config requires classifier_type 'capability'; otherwise it has no effect"
            );
            assert!(matches!(error, ValidationError::RequiresCapabilityType));
        }
        BoundaryCase::MissingCapabilityConfig => {
            let error = validate_config(ClassifierKind::Capability, None).unwrap_err();
            assert_eq!(
                error.to_string(),
                "capability_classifier_config is required when classifier_type is 'capability'"
            );
        }
        BoundaryCase::AllowsCapabilityAndOtherKinds => {
            let spec = Fixture::new();
            let capability = capability_config(&spec);
            validate_config(ClassifierKind::Capability, Some(&capability)).unwrap();
            validate_config(ClassifierKind::Llm, None).unwrap();
        }
        BoundaryCase::ValidBuiltInTiersPass => {
            let spec = Fixture::new();
            validate_tiers(&capability_config(&spec), &tiers()).unwrap();
        }
        BoundaryCase::TierDefinitionsRejected => {
            let spec = Fixture::new();
            let capability = capability_config(&spec);
            let mut configured = tiers();
            configured.definitions = Some(vec![TierDefinition {
                name: "SIMPLE".to_owned(),
                description: Some("the quick pool".to_owned()),
            }]);
            let error = validate_tiers(&capability, &configured).unwrap_err();
            assert_eq!(
                error.to_string(),
                "classifier_type 'capability' uses the built-in tier map and cannot be combined with tier_definitions"
            );
        }
        BoundaryCase::UnknownTierNamesTheActiveLadder => {
            let spec = Fixture::new().with_tiers("TINY", "COMPLEX");
            let capability = capability_config(&spec);
            let error = validate_tiers(&capability, &tiers()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "efficient_tier \"TINY\" is not an active tier: it must name one of SIMPLE, MEDIUM, COMPLEX, REASONING"
            );
            assert!(matches!(
                error,
                ValidationError::UnknownTier {
                    field: "efficient_tier",
                    ..
                }
            ));
        }
        BoundaryCase::EmptyTierPoolRejected => {
            let spec = Fixture::new();
            let capability = capability_config(&spec);
            let mut configured = tiers();
            let removed = configured.pools.shift_remove("COMPLEX");
            assert!(removed.is_some());
            let error = validate_tiers(&capability, &configured).unwrap_err();
            assert_eq!(
                error.to_string(),
                "capable_tier \"COMPLEX\" has no model configured in tiers"
            );
        }
        BoundaryCase::CapableNotHigherRejected => {
            let spec = Fixture::new().with_tiers("COMPLEX", "SIMPLE");
            let error = validate_tiers(&capability_config(&spec), &tiers()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "capable_tier must be a higher tier than efficient_tier"
            );
        }
        BoundaryCase::EqualTiersRejected => {
            let spec = Fixture::new().with_tiers("MEDIUM", "MEDIUM");
            let error = validate_tiers(&capability_config(&spec), &tiers()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "capable_tier must be a higher tier than efficient_tier"
            );
        }
        BoundaryCase::SystemPromptRejected => {
            let spec = Fixture::new().with_system_prompt("be terse");
            let classifier = classifier_config(&spec);
            let error = validate_prompt_policy(
                classifier.classifier_llm_config.as_ref(),
                None,
                None,
                ClassifierFallback::Heuristic,
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "classifier_type 'capability' uses the packaged capability card; classifier_llm_config.system_prompt and classification_rubric are not supported"
            );
        }
        BoundaryCase::RubricRejected => {
            let spec = Fixture::new().with_rubric(section::Rubric::Agentic);
            let classifier = classifier_config(&spec);
            let error = validate_prompt_policy(
                classifier.classifier_llm_config.as_ref(),
                None,
                None,
                ClassifierFallback::Heuristic,
            )
            .unwrap_err();
            assert!(matches!(error, ValidationError::LlmPrompt));
        }
        BoundaryCase::ClassificationPromptRejected => {
            let error = validate_prompt_policy(
                None,
                Some("classify this"),
                None,
                ClassifierFallback::Heuristic,
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "classifier_type 'capability' uses the packaged capability card; classification_prompt and classification_examples are not supported"
            );
        }
        BoundaryCase::ClassificationExamplesRejected => {
            let error =
                validate_prompt_policy(None, None, Some("examples"), ClassifierFallback::Heuristic)
                    .unwrap_err();
            assert!(matches!(error, ValidationError::ClassificationPrompt));
        }
        BoundaryCase::FallbackOverrideRejected => {
            let error = validate_prompt_policy(None, None, None, ClassifierFallback::DefaultModel)
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "classifier_type 'capability' always fails closed to capable_tier; classifier_fallback cannot override it"
            );
        }
        BoundaryCase::SettingsMissingClassifierConfig => {
            let error = resolve(&Fixture::new().without_classifier()).unwrap_err();
            assert_eq!(error.to_string(), "classifier_llm_config is not set");
            assert!(matches!(error, CapabilityError::MissingClassifierConfig));
        }
        BoundaryCase::SettingsUnknownTier => {
            let error = resolve(&Fixture::new().with_tiers("TINY", "COMPLEX")).unwrap_err();
            assert_eq!(error.to_string(), "\"TINY\" is not a built-in tier");
            assert!(matches!(error, CapabilityError::UnknownTier { .. }));
        }
        BoundaryCase::CancellationPropagates => {
            let (service, completion, _clock) = harness(&Fixture::new(), vec![Reply::Cancelled]);
            let error = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, CapabilityError::Cancelled));
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::CancellationKeepsCircuitClosed => {
            let (service, completion, _clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Cancelled,
                    verdict("a small edit", "SUP-1", "supported", "0.9", None),
                ],
            );
            let error = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, CapabilityError::Cancelled));
            let classification = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::CapabilityClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        BoundaryCase::CancelledProbeReopensHalfOpen => {
            let (service, completion, clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Timeout,
                    Reply::Cancelled,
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
            clock.store(30_000, Ordering::SeqCst);
            let error = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, CapabilityError::Cancelled));
            // the cancelled probe must reopen the breaker: once its new cooldown passes, a call classifies again
            clock.store(60_000, Ordering::SeqCst);
            let after = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(after.cause, RoutingDecisionCause::CapabilityClassifier);
            assert_eq!(completion.call_count(), 3);
        }
        BoundaryCase::SuccessfulProbeClosesCircuit => {
            let (service, completion, clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Timeout,
                    verdict("a small edit", "SUP-1", "supported", "0.9", None),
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
            clock.store(30_000, Ordering::SeqCst);
            let probe = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(probe.cause, RoutingDecisionCause::CapabilityClassifier);
            let after = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(after.cause, RoutingDecisionCause::CapabilityClassifier);
            assert_eq!(completion.call_count(), 3);
        }
        BoundaryCase::ConfiguredTimeoutExpires => {
            let (service, completion, _clock) = harness(
                &Fixture::new()
                    .with_breaker(COOLDOWN_SECONDS)
                    .with_timeout(5),
                vec![Reply::Slow],
            );
            let first = timeout(
                Duration::from_secs(5),
                service.classify(&request("summarise the ticket queue", &[], None)),
            )
            .await
            .expect("the configured timeout ends the provider call")
            .unwrap();
            assert_eq!(
                first.cause,
                RoutingDecisionCause::CapabilityClassifierFallback
            );
            assert_eq!(completion.call_count(), 1);
            let denied = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert!(denied.signals.contains(&CIRCUIT_OPEN_SIGNAL.to_owned()));
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::NonPositiveTimeoutFallsBackBeforeTheCall => {
            let (service, completion, _clock) = harness(
                &Fixture::new()
                    .with_breaker(COOLDOWN_SECONDS)
                    .with_timeout(-1),
                vec![verdict("a small edit", "SUP-1", "supported", "0.9", None)],
            );
            let first = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(first.signals, vec![CAPABILITY_FALLBACK_SIGNAL.to_owned()]);
            assert_eq!(completion.call_count(), 0);
            let denied = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert!(denied.signals.contains(&CIRCUIT_OPEN_SIGNAL.to_owned()));
            assert_eq!(completion.call_count(), 0);
        }
        BoundaryCase::DroppedHalfOpenProbeReopens => {
            let (service, completion, clock) = harness(
                &Fixture::new().with_breaker(COOLDOWN_SECONDS),
                vec![
                    Reply::Timeout,
                    Reply::Slow,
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
            clock.store(30_000, Ordering::SeqCst);
            let dropped = timeout(
                Duration::from_millis(5),
                service.classify(&request("summarise the ticket queue", &[], None)),
            )
            .await;
            dropped.unwrap_err();
            clock.store(60_000, Ordering::SeqCst);
            let after = service
                .classify(&request("summarise the ticket queue", &[], None))
                .await
                .unwrap();
            assert_eq!(after.cause, RoutingDecisionCause::CapabilityClassifier);
            assert_eq!(completion.call_count(), 3);
        }
    }
}
