#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rstest::rstest;
use tokio::time::timeout;

use betterlite_config::sections::llm_classifier as section;
use betterlite_models::decisions::Json;

use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::llm_classifier::circuit::ClassifierCircuit;
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;

use super::{Fixture, NEUTRAL, Reply, classified, clock_fn, harness, request};

#[derive(Clone, Copy)]
enum BoundaryCase {
    ThresholdEqualShortCircuits,
    ThresholdAboveCallsLlm,
    HybridExactlyOnBoundary,
    HybridExactlyAtMargin,
    HybridJustOutsideMargin,
    NoSignalNeverShortCircuits,
    CircuitAllowsNonTimeoutWhileClosed,
    CircuitOpensOnTimeout,
    CooldownBoundary,
    HalfOpenSingleCall,
    HalfOpenSuccessCloses,
    HalfOpenFailureReopens,
    StalePermitCannotClose,
    StalePermitCannotCloseHalfOpen,
    HalfOpenSuccessRecloses,
    CancellationPropagates,
    CancellationKeepsClosedCircuit,
    CancelledProbeReopensHalfOpen,
    DroppedCallRecordsFailure,
    DroppedHalfOpenProbeReopens,
    ConfiguredTimeoutExpires,
    NonPositiveTimeoutFallsBackBeforeTheCall,
    EncryptedTaskSkipsShortCircuit,
}

#[rstest]
#[case::threshold_equal_short_circuits(BoundaryCase::ThresholdEqualShortCircuits)]
#[case::threshold_above_calls_llm(BoundaryCase::ThresholdAboveCallsLlm)]
#[case::hybrid_exactly_on_boundary(BoundaryCase::HybridExactlyOnBoundary)]
#[case::hybrid_exactly_at_margin(BoundaryCase::HybridExactlyAtMargin)]
#[case::hybrid_just_outside_margin(BoundaryCase::HybridJustOutsideMargin)]
#[case::no_signal_never_short_circuits(BoundaryCase::NoSignalNeverShortCircuits)]
#[case::circuit_allows_non_timeout_while_closed(BoundaryCase::CircuitAllowsNonTimeoutWhileClosed)]
#[case::circuit_opens_on_timeout(BoundaryCase::CircuitOpensOnTimeout)]
#[case::cooldown_boundary(BoundaryCase::CooldownBoundary)]
#[case::half_open_single_call(BoundaryCase::HalfOpenSingleCall)]
#[case::half_open_success_closes(BoundaryCase::HalfOpenSuccessCloses)]
#[case::half_open_failure_reopens(BoundaryCase::HalfOpenFailureReopens)]
#[case::stale_permit_cannot_close(BoundaryCase::StalePermitCannotClose)]
#[case::stale_permit_cannot_close_half_open(BoundaryCase::StalePermitCannotCloseHalfOpen)]
#[case::half_open_success_recloses(BoundaryCase::HalfOpenSuccessRecloses)]
#[case::cancellation_propagates(BoundaryCase::CancellationPropagates)]
#[case::cancellation_keeps_closed_circuit(BoundaryCase::CancellationKeepsClosedCircuit)]
#[case::cancelled_probe_reopens_half_open(BoundaryCase::CancelledProbeReopensHalfOpen)]
#[case::dropped_call_records_failure(BoundaryCase::DroppedCallRecordsFailure)]
#[case::dropped_half_open_probe_reopens(BoundaryCase::DroppedHalfOpenProbeReopens)]
#[case::configured_timeout_expires(BoundaryCase::ConfiguredTimeoutExpires)]
#[case::non_positive_timeout_falls_back_before_the_call(
    BoundaryCase::NonPositiveTimeoutFallsBackBeforeTheCall
)]
#[case::encrypted_task_skips_short_circuit(BoundaryCase::EncryptedTaskSkipsShortCircuit)]
#[tokio::test]
async fn llm_classifier_boundaries(#[case] boundary: BoundaryCase) {
    match boundary {
        BoundaryCase::ThresholdEqualShortCircuits => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("SIMPLE");
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service
                .classify(&request("hello", &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::HeuristicFirstShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        BoundaryCase::ThresholdAboveCallsLlm => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.3, 0.0)
                .with_threshold("SIMPLE");
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::HybridExactlyOnBoundary => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid)
                .with_weights(0.5, 0.0)
                .with_boundaries([0.25_f64, 0.9_f64, 1.5_f64], 0.1);
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(classified(&outcome).score, None);
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::HybridExactlyAtMargin => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid)
                .with_weights(1.0, 0.0)
                .with_boundaries([0.25_f64, 0.9_f64, 1.5_f64], 0.25);
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"MEDIUM\"}",
                    cost: None,
                }],
            );
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::HybridJustOutsideMargin => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid)
                .with_weights(0.8, 0.0)
                .with_boundaries([0.25_f64, 0.9_f64, 1.5_f64], 0.1);
            let (service, completion, _clock) = harness(&fixture, Vec::new());
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&outcome);
            assert_eq!(classification.score, Some(0.4_f64));
            assert_eq!(
                classification.cause,
                RoutingDecisionCause::HybridShortCircuit
            );
            assert_eq!(completion.call_count(), 0);
        }
        BoundaryCase::NoSignalNeverShortCircuits => {
            let fixture = Fixture::new(section::ClassifierType::Hybrid)
                .with_weights(0.0, 0.0)
                .with_margin(0.05);
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"SIMPLE\"}",
                    cost: None,
                }],
            );
            let outcome = service
                .classify(&request(NEUTRAL, &[], None))
                .await
                .unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::CircuitAllowsNonTimeoutWhileClosed => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, false);
            assert_eq!(circuit.acquire_permit(), Some(0));
        }
        BoundaryCase::CircuitOpensOnTimeout => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            assert_eq!(circuit.acquire_permit(), None);
        }
        BoundaryCase::CooldownBoundary => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(29_999, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), None);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        BoundaryCase::HalfOpenSingleCall => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            assert_eq!(circuit.acquire_permit(), None);
        }
        BoundaryCase::HalfOpenSuccessCloses => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            circuit.record_success(1);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        BoundaryCase::HalfOpenFailureReopens => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            circuit.record_failure(1, false);
            assert_eq!(circuit.acquire_permit(), None);
            clock.store(60_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(2));
        }
        BoundaryCase::StalePermitCannotClose => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            circuit.record_success(0);
            circuit.record_failure(0, false);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
        }
        BoundaryCase::StalePermitCannotCloseHalfOpen => {
            let clock = Arc::new(AtomicU64::new(0));
            let circuit = ClassifierCircuit::new(30.0, clock_fn(Arc::clone(&clock)));
            // two calls admitted while closed share generation 0
            assert_eq!(circuit.acquire_permit(), Some(0));
            assert_eq!(circuit.acquire_permit(), Some(0));
            circuit.record_failure(0, true);
            clock.store(30_000, Ordering::SeqCst);
            assert_eq!(circuit.acquire_permit(), Some(1));
            // the completion from before the open cannot close the recovery probe
            circuit.record_success(0);
            assert_eq!(circuit.acquire_permit(), None);
        }
        BoundaryCase::HalfOpenSuccessRecloses => {
            let (service, completion, clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Timeout,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                    Reply::Verdict {
                        content: "{\"tier\": \"SIMPLE\"}",
                        cost: None,
                    },
                ],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            clock.store(30_000, Ordering::SeqCst);
            let probe = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&probe).cause,
                RoutingDecisionCause::LlmClassifier
            );
            let after = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&after).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 3);
        }
        BoundaryCase::CancellationPropagates => {
            let (service, _completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![Reply::Cancelled],
            );
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
        }
        BoundaryCase::CancellationKeepsClosedCircuit => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Cancelled,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        BoundaryCase::CancelledProbeReopensHalfOpen => {
            let (service, completion, clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![Reply::Timeout, Reply::Cancelled],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            clock.store(30_000, Ordering::SeqCst);
            let error = service
                .classify(&request("api", &[], None))
                .await
                .unwrap_err();
            assert!(matches!(error, ClassifierError::Cancelled));
            let denied = service.classify(&request("api", &[], None)).await.unwrap();
            assert!(
                classified(&denied)
                    .signals
                    .contains(&"classifier-circuit-open".to_owned())
            );
            assert_eq!(completion.call_count(), 2);
        }
        BoundaryCase::DroppedCallRecordsFailure => {
            let (service, completion, _clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Slow,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let request_value = request("api", &[], None);
            let dropped = timeout(Duration::from_millis(5), service.classify(&request_value)).await;
            let timed_out = dropped.is_err();
            assert!(timed_out);
            let outcome = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 2);
        }
        BoundaryCase::DroppedHalfOpenProbeReopens => {
            let (service, completion, clock) = harness(
                &Fixture::new(section::ClassifierType::Llm),
                vec![
                    Reply::Timeout,
                    Reply::Slow,
                    Reply::Verdict {
                        content: "{\"tier\": \"COMPLEX\"}",
                        cost: None,
                    },
                ],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            clock.store(30_000, Ordering::SeqCst);
            let probe = request("api", &[], None);
            let dropped = timeout(Duration::from_millis(5), service.classify(&probe)).await;
            let timed_out = dropped.is_err();
            assert!(timed_out);
            clock.store(60_000, Ordering::SeqCst);
            let after = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&after).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 3);
        }
        BoundaryCase::ConfiguredTimeoutExpires => {
            let fixture = Fixture::new(section::ClassifierType::Llm).with_timeout(5);
            let (service, completion, _clock) = harness(&fixture, vec![Reply::Slow]);
            let first = timeout(
                Duration::from_secs(5),
                service.classify(&request("api", &[], None)),
            )
            .await
            .expect("the configured timeout ends the provider call")
            .unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 1);
            let denied = service.classify(&request("api", &[], None)).await.unwrap();
            let classification = classified(&denied);
            assert_eq!(classification.cause, RoutingDecisionCause::HeuristicScorer);
            assert!(
                classification
                    .signals
                    .contains(&"classifier-circuit-open".to_owned())
            );
            assert_eq!(completion.call_count(), 1);
        }
        BoundaryCase::NonPositiveTimeoutFallsBackBeforeTheCall => {
            let fixture = Fixture::new(section::ClassifierType::Llm).with_timeout(-1);
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let first = service.classify(&request("api", &[], None)).await.unwrap();
            assert_eq!(
                classified(&first).cause,
                RoutingDecisionCause::HeuristicScorer
            );
            assert_eq!(completion.call_count(), 0);
            let denied = service.classify(&request("api", &[], None)).await.unwrap();
            assert!(
                classified(&denied)
                    .signals
                    .contains(&"classifier-circuit-open".to_owned())
            );
            assert_eq!(completion.call_count(), 0);
        }
        BoundaryCase::EncryptedTaskSkipsShortCircuit => {
            let fixture = Fixture::new(section::ClassifierType::HeuristicFirst)
                .with_weights(0.0, 1.0)
                .with_threshold("MEDIUM");
            let (service, completion, _clock) = harness(
                &fixture,
                vec![Reply::Verdict {
                    content: "{\"tier\": \"COMPLEX\"}",
                    cost: None,
                }],
            );
            let task: Json = serde_json::from_str(
                r#"{"type":"agent_message","id":"item-1","content":[{"type":"input_text","text":"hello"},{"type":"encrypted_content","encrypted_content":"blob"}]}"#,
            )
            .expect("the encrypted task");
            let encrypted = ClassifierRequest {
                prompt: "hello",
                system_prompt: None,
                request_kwargs: None,
                messages: &[],
                markers: &[],
                encrypted_task: Some(&task),
            };
            let outcome = service.classify(&encrypted).await.unwrap();
            assert_eq!(
                classified(&outcome).cause,
                RoutingDecisionCause::LlmClassifier
            );
            assert_eq!(completion.call_count(), 1);
        }
    }
}
