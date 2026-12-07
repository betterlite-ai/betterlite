#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::time::timeout;

use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::tier_definitions::checks::ClassifierFallback;

use super::super::service::JevClassifierService;
use super::super::verdict::JevClassification;
use super::jev_classifier_behaviors::{
    CapturingObserver, Reply, ScriptedTransport, classified, deciding_http, harness,
};
use super::{PROMPT, request, section_config, service, settings, tiers, verdict_body};

#[tokio::test]
async fn a_cancelled_call_reopens_the_half_open_circuit() {
    let (classifier, mut transport, clock) = cancelling_setup();
    let first = verdict_of(&classifier, &mut transport).await;
    assert_eq!(
        classified(&first.outcome).cause,
        RoutingDecisionCause::HeuristicScorer
    );
    clock.store(31_000, Ordering::SeqCst);
    let cancelled = timeout(
        Duration::from_millis(1),
        verdict_of(&classifier, &mut transport),
    )
    .await;
    let _probe = cancelled.expect_err("the probe is cancelled before it answers");
    clock.store(62_000, Ordering::SeqCst);
    let recovered = verdict_of(&classifier, &mut transport).await;
    assert_eq!(
        classified(&recovered.outcome).tier,
        Tier::BuiltIn(ComplexityTier::Simple)
    );
    assert_eq!(transport.call_count(), 3);
    let closed = verdict_of(&classifier, &mut transport).await;
    assert_eq!(
        classified(&closed.outcome).tier,
        Tier::BuiltIn(ComplexityTier::Simple)
    );
    assert_eq!(transport.call_count(), 4);
}

fn cancelling_setup() -> (JevClassifierService, ScriptedTransport, Arc<AtomicU64>) {
    let mut configured = settings(
        &section_config(),
        &tiers(&["SIMPLE"]),
        ClassifierFallback::Heuristic,
    );
    configured.timeout = Duration::from_millis(5);
    harness(
        configured,
        None,
        vec![
            Reply::Hang,
            Reply::Hang,
            Reply::Http {
                status: 200,
                body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
            },
            Reply::Http {
                status: 200,
                body: verdict_body("SIMPLE", 0.9_f64, &[("SIMPLE", 0.9_f64)], None, None),
            },
        ],
    )
}

async fn verdict_of(
    classifier: &JevClassifierService,
    transport: &mut ScriptedTransport,
) -> JevClassification {
    classifier
        .classify(&request(PROMPT, None, None), transport)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_late_verdict_after_a_cancelled_call_never_logs() {
    let observer = Arc::new(CapturingObserver::default());
    let clock = Arc::new(AtomicU64::new(0));
    let classifier = service(
        deciding_http(&["SIMPLE"]),
        Some(Arc::<CapturingObserver>::clone(&observer)),
        Arc::clone(&clock),
    );
    let mut transport = ScriptedTransport::new(vec![Reply::Hang]);
    let cancelled = timeout(
        Duration::from_millis(5),
        classifier.classify(&request(PROMPT, None, None), &mut transport),
    )
    .await;
    let _elapsed = cancelled.expect_err("the call is cancelled while the reply is pending");
    assert!(observer.records().is_empty());
    assert_eq!(transport.call_count(), 1);
}

#[tokio::test]
async fn a_zero_timeout_fails_without_a_reply() {
    let mut configured = settings(
        &section_config(),
        &tiers(&["SIMPLE"]),
        ClassifierFallback::Heuristic,
    );
    configured.timeout = Duration::ZERO;
    let (service, mut transport, _clock) = harness(configured, None, vec![Reply::Hang]);
    let outcome = service
        .classify(&request(PROMPT, None, None), &mut transport)
        .await
        .unwrap();
    assert_eq!(outcome.verdict, None);
    assert_eq!(transport.call_count(), 1);
}
