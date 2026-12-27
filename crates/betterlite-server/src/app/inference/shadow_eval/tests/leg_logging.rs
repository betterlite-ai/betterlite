#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_models::decisions::Json;
use betterlite_server_inference::shadow_calls::{
    ShadowRouter, ShadowRouterError, ShadowRouterProvider as _,
};
use indexmap::IndexMap;
use uuid::Uuid;

use super::support::{ANSWER, json, json_reply, routed_state, upstream};
use super::{judge_call, shadow_call};
use crate::app::inference::shadow_eval::shadow_routers;
use crate::app::inference::success_logging::tests::recording::{
    Logged, SeenSuccesses, record_successes,
};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

const BUDGET_RESERVATION: &str = "user_api_key_budget_reservation";

// the parent request's identity as auth stamped it, with the reservation a detached leg never carries
fn parent_metadata() -> IndexMap<String, Json> {
    IndexMap::from([
        (
            String::from("user_api_key_hash"),
            Json::Text(String::from("hash-parent")),
        ),
        (
            String::from("user_api_key_team_id"),
            Json::Text(String::from("team-a")),
        ),
        (
            String::from(BUDGET_RESERVATION),
            json(r#"{"reservation_id":"held-parent"}"#),
        ),
    ])
}

fn leg_metadata(origin: Origin) -> IndexMap<String, Json> {
    forward(&parent_metadata(), origin, Forwarding::Detached).unwrap()
}

// the success handler records before shadow_routers takes its exit, so every leg logs into the returned list
fn recorded_state(base: &str) -> (Arc<ServerState>, Arc<SeenSuccesses>) {
    let state = routed_state(base);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    (state, seen)
}

async fn shadow_leg(shadow: &dyn ShadowRouter, model: &str) -> Result<Json, ShadowRouterError> {
    let mut metadata = leg_metadata(Origin::ShadowEvalRouter);
    let mut call = shadow_call(&mut metadata, IndexMap::new());
    call.model = model;
    shadow.acompletion(call).await
}

fn assert_forwarded_identity(logged: &Logged, origin: &str) {
    let metadata = &logged.litellm_metadata;
    assert_eq!(
        metadata.get("user_api_key_hash"),
        Some(&Json::Text(String::from("hash-parent")))
    );
    assert_eq!(
        metadata.get("user_api_key_team_id"),
        Some(&Json::Text(String::from("team-a")))
    );
    assert_eq!(
        metadata.get("internal_call_origin"),
        Some(&Json::Text(origin.to_owned()))
    );
    assert!(!metadata.contains_key(BUDGET_RESERVATION));
}

#[tokio::test]
async fn leg_logging_served_shadow_leg_logs_once_with_the_forwarded_identity() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_forwarded_identity(&logged[0], "shadow_eval_router");
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn leg_logging_each_shadow_leg_gets_a_call_id_of_its_own() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 2);
    let first = Uuid::parse_str(&logged[0].call_id).unwrap();
    let second = Uuid::parse_str(&logged[1].call_id).unwrap();
    assert_eq!(first.get_version_num(), 4_usize);
    assert_eq!(second.get_version_num(), 4_usize);
    assert_ne!(first, second);
}

#[tokio::test]
async fn leg_logging_router_judge_logs_once_with_its_origin() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let judge = shadow_routers(&state).unwrap().judge_router().unwrap();
    let mut call = judge_call("chat", Some(Vec::new()));
    let metadata = leg_metadata(Origin::ShadowEvalJudge);
    call.params
        .insert(String::from("metadata"), Json::Object(metadata));
    judge.acompletion(call).await.unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_forwarded_identity(&logged[0], "shadow_eval_judge");
}

#[tokio::test]
async fn leg_logging_shadow_leg_no_deployment_serves_logs_nothing() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let error = shadow_leg(shadow.as_ref(), "unserved-shadow")
        .await
        .unwrap_err();
    assert!(!error.message.is_empty());
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
    assert!(provider.requests().await.is_empty());
}
