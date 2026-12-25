use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use serde_json::json;

use crate::cooldown_decisions::failure::{ErrorStatus, FailureClass, Seconds};
use crate::cooldown_policy::service::CooldownSource;
use crate::router_runtime_settings::applied::{AppliedSettings, AppliedSource};

use super::support::{
    Fixture, attempt, deployment, failure, harness, policy, rate_limit, ratio_policy, stored_record,
};

struct FixedApplied {
    settings: Arc<AppliedSettings>,
}

impl AppliedSource for FixedApplied {
    fn applied(&self) -> Arc<AppliedSettings> {
        Arc::clone(&self.settings)
    }
}

fn source(key: &str, value: JsonValue) -> Arc<dyn AppliedSource> {
    let values = BTreeMap::from([(key.to_owned(), value)]);
    Arc::new(FixedApplied {
        settings: Arc::new(AppliedSettings::from_values(&values).unwrap()),
    })
}

#[tokio::test]
async fn applied_cooldown_time_sets_the_cooldown_and_the_router_time() {
    let limited = rate_limit(429);
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), policy(0_u32));
    assert_eq!(harness.service.applied.cooldown_time(), Seconds(5.0_f64));
    harness
        .service
        .applied
        .attach(source("cooldown_time", json!(60_i64)));
    assert_eq!(harness.service.applied.cooldown_time(), Seconds(60.0_f64));
    assert!(
        harness
            .cooling(CooldownSource::Callback(&attempt("a", &limited)))
            .await
            .unwrap()
    );
    let record = stored_record(&harness.shared, "a").unwrap();
    assert_eq!(record.cooldown_time.to_bits(), 60.0_f64.to_bits());
}

#[tokio::test]
async fn applied_without_a_cooldown_time_keeps_the_startup_time() {
    let harness = harness(Fixture::new(vec![deployment("gpt", "a")]), policy(0_u32));
    harness
        .service
        .applied
        .attach(source("num_retries", json!(3_i64)));
    assert_eq!(harness.service.applied.cooldown_time(), Seconds(5.0_f64));
}

#[tokio::test]
async fn applied_allowed_fails_changes_the_decision_for_a_500() {
    let server_error = failure(FailureClass::InternalServer, ErrorStatus::Code(500_i64));
    let fixture = Fixture::new(vec![deployment("gpt", "a"), deployment("gpt", "b")]);
    let harness = harness(fixture, ratio_policy());
    let attempt = attempt("a", &server_error);
    assert!(
        !harness
            .cooling(CooldownSource::Callback(&attempt))
            .await
            .unwrap()
    );
    harness
        .service
        .applied
        .attach(source("allowed_fails", json!(0_i64)));
    assert!(
        harness
            .cooling(CooldownSource::Callback(&attempt))
            .await
            .unwrap()
    );
    assert!(stored_record(&harness.shared, "a").is_some());
    assert!(stored_record(&harness.shared, "b").is_none());
}
