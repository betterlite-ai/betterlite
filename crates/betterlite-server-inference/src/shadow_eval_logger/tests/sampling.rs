#![cfg(test)]

use std::collections::BTreeSet;

use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use super::support::{
    Fixture, count, epoch, job, loaded, loaded_many, log_success, payload, request_metadata,
};
use crate::shadow_eval_job_loading::jobs::{ActiveShadowEvalJob, ShadowEvalDirection};

fn keyed(jobs: Vec<ActiveShadowEvalJob>) -> Fixture {
    let fixture = Fixture::new();
    fixture.jobs.set(loaded(("key", "key-hash"), jobs));
    fixture
}

async fn run(fixture: &Fixture, request: StandardLoggingPayload, metadata: IndexMap<String, Json>) {
    log_success(fixture, request, metadata).await;
    fixture.finish().await;
}

fn sampled_ids(fixture: &Fixture) -> Vec<String> {
    fixture
        .evaluation
        .calls()
        .into_iter()
        .map(|call| call.job.id)
        .collect()
}

fn routed(model: Option<&str>) -> IndexMap<String, Json> {
    let mut metadata = request_metadata();
    if let Some(model) = model {
        metadata.insert(
            "routing_decision".to_owned(),
            Json::Object(IndexMap::from([(
                "router_model_name".to_owned(),
                Json::Text(model.to_owned()),
            )])),
        );
    }
    metadata
}

#[tokio::test]
async fn key_team_and_user_each_contribute_their_jobs_in_that_order() {
    let fixture = Fixture::new();
    fixture.jobs.set(loaded_many(vec![
        (("key", "key-hash"), vec![job("key-job", &["a"])]),
        (("team", "team-1"), vec![job("team-job", &["a"])]),
        (("user", "user-1"), vec![job("user-job", &["a"])]),
    ]));
    let mut request = payload();
    request.metadata.user_api_key_team_id = Some("team-1".to_owned());
    request.metadata.user_api_key_user_id = Some("user-1".to_owned());
    run(&fixture, request, request_metadata()).await;
    assert_eq!(
        sampled_ids(&fixture),
        vec!["key-job", "team-job", "user-job"]
    );
}

#[tokio::test]
async fn a_jwt_request_matches_on_team_and_user_only() {
    let fixture = Fixture::new();
    fixture.jobs.set(loaded_many(vec![
        (("key", "key-hash"), vec![job("key-job", &["a"])]),
        (("team", "team-1"), vec![job("team-job", &["a"])]),
        (("user", "user-1"), vec![job("user-job", &["a"])]),
    ]));
    let mut request = payload();
    request.metadata.user_api_key_hash = None;
    request.metadata.user_api_key_team_id = Some("team-1".to_owned());
    request.metadata.user_api_key_user_id = Some("user-1".to_owned());
    run(&fixture, request, request_metadata()).await;
    assert_eq!(sampled_ids(&fixture), vec!["team-job", "user-job"]);
}

#[tokio::test]
async fn no_job_group_for_the_request_target_samples_nothing() {
    let fixture = Fixture::new();
    fixture
        .jobs
        .set(loaded(("team", "other-team"), vec![job("job-1", &["a"])]));
    run(&fixture, payload(), request_metadata()).await;
    assert_eq!(fixture.jobs.reads(), 1);
    assert!(fixture.evaluation.calls().is_empty());
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn an_expired_job_is_not_this_requests_traffic() {
    let mut expired = job("job-1", &["a"]);
    expired.ends_at = epoch();
    let fixture = keyed(vec![expired]);
    run(&fixture, payload(), request_metadata()).await;
    assert!(fixture.evaluation.calls().is_empty());
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn a_job_at_its_turn_budget_is_skipped_silently() {
    let mut exhausted = job("job-1", &["a"]);
    exhausted.attempts = 5;
    let fixture = keyed(vec![exhausted]);
    run(&fixture, payload(), request_metadata()).await;
    assert!(fixture.evaluation.calls().is_empty());
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn the_turn_budget_counts_the_starts_this_pod_already_admitted() {
    let fixture = keyed(vec![job("job-1", &["a"])]);
    fixture
        .logger
        .admission
        .lock()
        .unwrap()
        .job_starts
        .insert("job-1".to_owned(), 5);
    run(&fixture, payload(), request_metadata()).await;
    assert!(fixture.evaluation.calls().is_empty());
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn a_job_at_its_budget_is_skipped_silently() {
    let mut spent = job("job-1", &["a"]);
    spent.max_budget = Some(Decimal::ONE);
    spent.spend = Decimal::ONE;
    let fixture = keyed(vec![spent]);
    run(&fixture, payload(), request_metadata()).await;
    assert!(fixture.evaluation.calls().is_empty());
    assert!(fixture.funnel.events().is_empty());
}

#[rstest]
#[case::one_of_its_arms(Some("arm-b"), false)]
#[case::another_router(Some("plain"), true)]
#[case::no_router_at_all(None, true)]
#[tokio::test]
async fn a_forward_job_skips_traffic_any_of_its_arms_served(
    #[case] routed_by: Option<&str>,
    #[case] admitted: bool,
) {
    let mut forward = job("job-1", &["arm-a", "arm-b"]);
    forward.router_name = "arm-a".to_owned();
    let fixture = keyed(vec![forward]);
    run(&fixture, payload(), routed(routed_by)).await;
    assert_eq!(fixture.evaluation.calls().len(), count(admitted));
}

#[rstest]
#[case::its_own_router(Some("arm-a"), true)]
#[case::another_router(Some("arm-b"), false)]
#[case::no_router_at_all(None, false)]
#[tokio::test]
async fn a_reverse_job_takes_only_its_own_router(
    #[case] routed_by: Option<&str>,
    #[case] admitted: bool,
) {
    let mut reverse = job("job-1", &["arm-a"]);
    reverse.direction = ShadowEvalDirection::Reverse;
    reverse.baseline_model = Some("gpt-4o-mini".to_owned());
    let fixture = keyed(vec![reverse]);
    run(&fixture, payload(), routed(routed_by)).await;
    assert_eq!(fixture.evaluation.calls().len(), count(admitted));
}

#[rstest]
#[case::in_scope(Some("gpt-4o"), true)]
#[case::out_of_scope(Some("gpt-4"), false)]
#[case::no_group(None, false)]
#[tokio::test]
async fn the_model_scope_matches_the_payload_model_group(
    #[case] group: Option<&str>,
    #[case] admitted: bool,
) {
    let mut scoped = job("job-1", &["a"]);
    scoped.models = BTreeSet::from(["gpt-4o".to_owned()]);
    let fixture = keyed(vec![scoped]);
    let mut request = payload();
    request.model_group = group.map(str::to_owned);
    run(&fixture, request, request_metadata()).await;
    assert_eq!(fixture.evaluation.calls().len(), count(admitted));
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn a_request_group_resolves_through_the_router_alias_map() {
    let mut scoped = job("job-1", &["a"]);
    scoped.models = BTreeSet::from(["gpt-4o".to_owned()]);
    let fixture = keyed(vec![scoped]);
    fixture.router.alias("alias-a", "gpt-4o");
    let mut request = payload();
    request.model_group = Some("alias-a".to_owned());
    run(&fixture, request, request_metadata()).await;
    assert_eq!(sampled_ids(&fixture), vec!["job-1"]);
}

#[tokio::test]
async fn a_job_model_resolves_through_the_router_alias_map() {
    let mut scoped = job("job-1", &["a"]);
    scoped.models = BTreeSet::from(["alias-b".to_owned()]);
    let fixture = keyed(vec![scoped]);
    fixture.router.alias("alias-b", "gpt-4o");
    let mut request = payload();
    request.model_group = Some("gpt-4o".to_owned());
    run(&fixture, request, request_metadata()).await;
    assert_eq!(sampled_ids(&fixture), vec!["job-1"]);
}

#[rstest]
#[case::a_hit(100.0_f64, false)]
#[case::a_miss(0.0_f64, true)]
#[tokio::test]
async fn a_lost_dice_roll_is_counted_as_not_sampled(
    #[case] percentage: f64,
    #[case] counted: bool,
) {
    let mut rolled = job("job-1", &["a"]);
    rolled.shadow_percentage = percentage;
    let fixture = keyed(vec![rolled]);
    run(&fixture, payload(), request_metadata()).await;
    assert_eq!(fixture.evaluation.calls().len(), count(!counted));
    let expected = if counted {
        vec![("job-1".to_owned(), FunnelStage::NotSampled)]
    } else {
        Vec::new()
    };
    assert_eq!(fixture.funnel.events(), expected);
}

#[tokio::test]
async fn a_refilling_job_read_resets_the_pod_starts() {
    let fixture = Fixture::new();
    let mut jobs = loaded(("key", "key-hash"), vec![job("job-1", &["a"])]);
    jobs.refilled = true;
    fixture.jobs.set(jobs);
    fixture
        .logger
        .admission
        .lock()
        .unwrap()
        .job_starts
        .insert("job-1".to_owned(), 5);
    run(&fixture, payload(), request_metadata()).await;
    assert_eq!(sampled_ids(&fixture), vec!["job-1"]);
    let state = fixture.logger.admission.lock().unwrap();
    assert_eq!(state.job_starts.get("job-1"), Some(&1));
    assert_eq!(state.in_flight, 0);
}
