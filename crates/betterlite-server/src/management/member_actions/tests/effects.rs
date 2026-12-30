use super::super::backend::Backend;
use super::super::effects::Effects;
use super::{database::setup, request};
use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;
use axum::http::StatusCode;
use betterlite_auth::auth_cache::keys::CacheKey;
use rstest::rstest;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

#[tokio::test]
async fn effects_share_the_audit_sink() {
    let (fixture, state, store) = setup().await;
    Slot::install(&state).await.unwrap();
    let composed = Slot::composed(&state.auth_key_lookup).unwrap();
    let tasks = TaskTracker::new();
    let backend = Backend {
        state: &state,
        stores: state.shared.routed_db.as_ref().unwrap(),
        tasks: &tasks,
    };
    let effects = Effects::build(&backend, Arc::clone(&composed.invalidation));
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(&effects.sink, &parts.sink));
    assert!(Arc::ptr_eq(&effects.keys.scheduler, &parts.scheduler));
    drop(effects);
    drop(composed);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::enabled(false, true, StatusCode::OK)]
#[case::disabled(true, false, StatusCode::OK)]
#[case::unsupported(true, true, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn callback_config_fails_closed(
    #[values("bulk_delete", "bulk_update")] action: &str,
    #[case] callbacks: bool,
    #[case] enabled: bool,
    #[case] expected: StatusCode,
) {
    let (fixture, state, store) = setup().await;
    let mut config = state.config.clone();
    config.sections.audit_events.store_audit_logs = Some(enabled);
    if callbacks {
        config
            .sections
            .audit_events
            .audit_log_callbacks
            .push("custom".to_owned());
    }
    let configured = state_for(&config);
    let (status, body) = request(&configured, action, r#"{"members":[{"user_id":"first"}]}"#).await;
    assert_eq!(status, expected, "{body}");
    let client = store.session().await.unwrap();
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        let count: i64 = client
            .query_one(
                r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE team_id='team'"#,
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 2);
    }
    if !enabled {
        let count: i64 = client
            .query_one(r#"SELECT count(*) FROM "LiteLLM_AuditLog""#, &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 0);
    }
    drop(client);
    drop(configured);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn updates_evict_member_cache() {
    let (fixture, state, store) = setup().await;
    Slot::install(&state).await.unwrap();
    let composed = Slot::composed(&state.auth_key_lookup).unwrap();
    let key = CacheKey::TeamMembershipAuth {
        team_id: "team",
        user_id: "first",
    }
    .render();
    composed
        .invalidation
        .cache_management_object(&key, &"stale")
        .await
        .unwrap();
    assert!(composed.cache.async_get(&key, false).await.is_some());
    let (status, body) = request(
        &state,
        "bulk_update",
        r#"{"members":[{"user_id":"first","rpm_limit":12}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(composed.cache.async_get(&key, false).await.is_none());
    drop(composed);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}
