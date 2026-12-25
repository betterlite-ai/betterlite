use std::error::Error;
use std::sync::Arc;

use betterlite_router::router_core::services::DEFAULT_MIN_COOLDOWN;

use super::support::{caches, clock, config, cool_rate_limited, load, router};
use crate::router_caches::reads::CooldownReads;
use crate::router_caches::{RouterCaches, RouterCachesError};

fn ids() -> Vec<String> {
    vec![String::from("dep-1"), String::from("dep-2")]
}

#[tokio::test]
async fn caches_a_cooled_deployment_is_named_by_the_reads() {
    let loaded = config();
    let fixture_router = router(&loaded);
    let built = caches(&loaded);
    assert!(
        cool_rate_limited(&built, &fixture_router)
            .await
            .expect("the cooldown call completes")
    );
    let reads = CooldownReads {
        service: Arc::clone(&built.cooldowns),
    };
    let model_ids = ids();
    assert_eq!(reads.cooling(&model_ids).await, vec![String::from("dep-1")]);
    assert_eq!(
        reads.cooldown_list(&fixture_router),
        vec![String::from("dep-1")]
    );
    assert_eq!(reads.min_cooldown(&model_ids).to_bits(), 30.0_f64.to_bits());
}

#[tokio::test]
async fn caches_the_service_counts_the_minute_failure_in_the_returned_counters() {
    let loaded = config();
    let fixture_router = router(&loaded);
    let built = caches(&loaded);
    assert!(
        cool_rate_limited(&built, &fixture_router)
            .await
            .expect("the cooldown call completes")
    );
    assert_eq!(built.counters.failures_for_minute("dep-1"), 1);
}

#[test]
fn caches_a_non_finite_failure_ratio_answers_the_policy_error() {
    let mut loaded = config();
    loaded.sections.cooldown_decisions.failure_ratio_threshold = f64::NAN;
    let error = RouterCaches::new(&loaded, None, clock())
        .err()
        .expect("the non-finite threshold fails the policy");
    let RouterCachesError::Policy(policy) = &error else {
        panic!("the non-finite threshold is a policy error");
    };
    assert!(Error::source(&error).is_some());
    assert!(Error::source(policy).is_some());
}

#[tokio::test]
async fn caches_without_a_remote_keeps_the_cooldown_in_memory() {
    let loaded = config();
    let fixture_router = router(&loaded);
    let built = caches(&loaded);
    assert!(
        cool_rate_limited(&built, &fixture_router)
            .await
            .expect("the cooldown call completes")
    );
    let reads = CooldownReads {
        service: Arc::clone(&built.cooldowns),
    };
    let model_ids = ids();
    assert_eq!(
        reads.cooldown_list(&fixture_router),
        vec![String::from("dep-1")]
    );
    assert_eq!(reads.cooling(&model_ids).await, vec![String::from("dep-1")]);
}

#[tokio::test]
async fn caches_a_read_error_falls_back_to_no_filter_and_the_router_default() {
    let loaded = config();
    let built = caches(&loaded);
    let reads = CooldownReads {
        service: Arc::clone(&built.cooldowns),
    };
    let ids = vec!["a".repeat(2_000)];
    assert!(reads.cooling(&ids).await.is_empty());
    assert_eq!(
        reads.min_cooldown(&ids).to_bits(),
        DEFAULT_MIN_COOLDOWN.to_bits()
    );
}

#[test]
fn caches_a_cooldown_list_read_error_answers_an_empty_list() {
    let long_id = "a".repeat(2_000);
    let loaded = load(&format!(
        "model_list:\n  - model_name: g\n    litellm_params: {{model: openai/gpt-4o}}\n    model_info: {{id: \"{long_id}\"}}\nrouter_settings:\n  cooldown_time: 30\n"
    ));
    let fixture_router = router(&loaded);
    let built = caches(&loaded);
    let reads = CooldownReads {
        service: Arc::clone(&built.cooldowns),
    };
    assert!(reads.cooldown_list(&fixture_router).is_empty());
}
