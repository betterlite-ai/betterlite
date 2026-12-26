use std::sync::Arc;

use crate::cooldown_decisions::failure::{ErrorStatus, FailureClass, Seconds};
use crate::cooldown_decisions::policy::CooldownPolicy;
use crate::cooldown_policy::direct::SetCooldown as _;
use crate::cooldown_policy::event::CooldownObserver;
use crate::cooldown_policy::service::{CooldownCall, CooldownSource};

use super::support::{
    Fixture, RecordingObserver, attempt, deployment, failure, harness, policy, rate_limit,
    ratio_policy, stored_record,
};

#[tokio::test]
async fn direct_set_cools_a_401_without_counting_a_minute_failure() {
    let failure = failure(FailureClass::Authentication, ErrorStatus::Code(401));
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), ratio_policy());
    let call = CooldownCall {
        deployment_id: "a",
        failure: &failure,
        exception: "probe failure",
        time_to_cooldown: Some(Seconds(5.0_f64)),
        requested_model_group: None,
    };
    let lookup = harness.fixture.lookup();
    let cooled = harness
        .service
        .set_cooldown_deployments(&lookup, &call)
        .await
        .unwrap();
    assert!(cooled);
    assert!(stored_record(&harness.shared, "a").is_some());
    assert_eq!(harness.counters.failures_for_minute("a"), 0);
}

#[tokio::test]
async fn direct_set_answers_false_when_cooldowns_are_disabled() {
    let failure = failure(FailureClass::Authentication, ErrorStatus::Code(401));
    let call = CooldownCall {
        deployment_id: "a",
        failure: &failure,
        exception: "probe failure",
        time_to_cooldown: Some(Seconds(5.0_f64)),
        requested_model_group: None,
    };
    let enabled = harness(Fixture::new(vec![deployment("gpt", "a")]), ratio_policy());
    let enabled_lookup = enabled.fixture.lookup();
    assert!(
        enabled
            .service
            .set_cooldown_deployments(&enabled_lookup, &call)
            .await
            .unwrap()
    );
    assert!(stored_record(&enabled.shared, "a").is_some());
    let disabled = harness(
        Fixture::new(vec![deployment("gpt", "a")]),
        CooldownPolicy {
            disable_cooldowns: true,
            ..ratio_policy()
        },
    );
    let disabled_lookup = disabled.fixture.lookup();
    let cooled = disabled
        .service
        .set_cooldown_deployments(&disabled_lookup, &call)
        .await
        .unwrap();
    assert!(!cooled);
    assert!(stored_record(&disabled.shared, "a").is_none());
    assert_eq!(disabled.counters.failures_for_minute("a"), 0);
}

#[tokio::test]
async fn direct_shared_counters_show_the_callback_failure() {
    let failure = rate_limit(429);
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), policy(3_u32));
    let reader = Arc::clone(&harness.counters);
    let callback = attempt("a", &failure);
    let cooled = harness
        .cooling(CooldownSource::Callback(&callback))
        .await
        .unwrap();
    assert!(!cooled);
    assert_eq!(reader.failures_for_minute("a"), 1);
}

#[tokio::test]
async fn local_reads_answer_the_cooling_ids_and_minimum_from_memory() {
    let failure = rate_limit(429);
    let mut settings = policy(0_u32);
    settings.cooldown_time = Seconds(7.5_f64);
    let harness = harness(
        Fixture::new(vec![deployment("gpt", "a"), deployment("gpt", "b")]),
        settings,
    );
    let all = vec![String::from("a"), String::from("b")];
    let only_b = vec![String::from("b")];
    assert!(harness.service.local_cooling_ids(&all).unwrap().is_empty());
    assert_eq!(
        harness.service.local_min_cooldown(&all).unwrap().to_bits(),
        5.0_f64.to_bits()
    );
    let cooled = harness
        .cooling(CooldownSource::Callback(&attempt("a", &failure)))
        .await
        .unwrap();
    assert!(cooled);
    let ids = harness.service.local_cooling_ids(&all).unwrap();
    assert_eq!(ids, vec![String::from("a")]);
    assert!(
        harness
            .service
            .local_cooling_ids(&only_b)
            .unwrap()
            .is_empty()
    );
    let minimum_b = harness
        .service
        .local_min_cooldown(&only_b)
        .unwrap()
        .to_bits();
    assert_eq!(minimum_b, 5.0_f64.to_bits());
    let minimum_all = harness.service.local_min_cooldown(&all).unwrap().to_bits();
    assert_eq!(minimum_all, 7.5_f64.to_bits());
}

#[tokio::test]
async fn an_observer_attached_after_build_sees_the_next_cooldown_once() {
    let failure = rate_limit(429);
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), policy(0_u32));
    let observer = Arc::new(RecordingObserver::default());
    let attached: Arc<dyn CooldownObserver> = Arc::<RecordingObserver>::clone(&observer);
    harness.service.attach_observer(attached);
    let cooled = harness
        .cooling(CooldownSource::Callback(&attempt("a", &failure)))
        .await
        .unwrap();
    assert!(cooled);
    assert_eq!(observer.recorded().len(), 1);
    assert_eq!(harness.events.recorded().len(), 1);
    assert_eq!(observer.recorded()[0], harness.events.recorded()[0]);
    assert_eq!(observer.recorded()[0].model_id, "a");
}

#[tokio::test]
async fn an_observer_attached_twice_sees_a_cooldown_once() {
    let failure = rate_limit(429);
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), policy(0_u32));
    let observer = Arc::new(RecordingObserver::default());
    let attached: Arc<dyn CooldownObserver> = Arc::<RecordingObserver>::clone(&observer);
    harness
        .service
        .attach_observer(Arc::<dyn CooldownObserver>::clone(&attached));
    harness.service.attach_observer(attached);
    let cooled = harness
        .cooling(CooldownSource::Callback(&attempt("a", &failure)))
        .await
        .unwrap();
    assert!(cooled);
    assert_eq!(observer.recorded().len(), 1);
}
