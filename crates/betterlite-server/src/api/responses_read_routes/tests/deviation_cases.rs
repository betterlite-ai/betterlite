#![cfg(test)]

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;

use super::harness::{
    FakeProcessor, FakeReply, MODEL_BODY, MemoryCache, completion_default, detail_text, managed_id,
    master_config, memory_store, no_cache_store, permission_error_is, polling_router,
    provider_request, read_state, record_for, router_for, send, text_at,
};
use super::hook_cases::production_hooks;
use crate::api::responses_read_routes::processor::ResponsesProcessor;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::{caller_through_key_stage, master_caller};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

fn owner_callers() -> (AuthContext, AuthContext) {
    let caller_a = caller_through_key_stage(r#"{"user_id":"user-a","team_id":"team_a"}"#);
    let caller_b = caller_through_key_stage(r#"{"user_id":"user-b","team_id":"team_b"}"#);
    (caller_a, caller_b)
}

async fn foreign_provider_id_denied(
    server: &Arc<ServerState>,
    managed: &str,
    caller: &AuthContext,
) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    let (state, _recorder) = read_state(server, completion_default(), processor, no_cache_store());
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}");
    let request = provider_request(Method::GET, &path, MODEL_BODY, caller, "dev-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let body = answer.json();
    assert!(body.get("error").is_some());
    assert!(body.get("detail").is_none());
    permission_error_is(&body);
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("dev-call")
    );
    assert!(fake.calls().is_empty());
}

async fn foreign_polling_record_denied(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = Arc::new(MemoryCache::default());
    cache.seed(
        "litellm_poll_dev",
        &record_for("litellm_poll_dev", "in_progress"),
    );
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    let request = provider_request(
        Method::GET,
        "/v1/responses/litellm_poll_dev",
        "",
        caller,
        "dev-call",
    );
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let body = answer.json();
    assert!(body.get("error").is_some());
    assert!(body.get("detail").is_none());
    permission_error_is(&body);
    assert!(cache.stored("litellm_poll_dev").is_some());
}

async fn missing_polling_record_is_404(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = Arc::new(MemoryCache::default());
    let (router, _fake) = polling_router(server, memory_store(cache));
    let request = provider_request(
        Method::GET,
        "/v1/responses/litellm_poll_absent",
        "",
        caller,
        "dev-call",
    );
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
        detail_text(&answer),
        "Polling response litellm_poll_absent not found or expired"
    );
}

async fn owner_and_admin_reach_polling(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = Arc::new(MemoryCache::default());
    cache.seed(
        "litellm_poll_dev",
        &record_for("litellm_poll_dev", "in_progress"),
    );
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    let path = "/v1/responses/litellm_poll_dev";
    let owner = send(
        &router,
        provider_request(Method::GET, path, "", caller, "dev-call"),
    )
    .await;
    assert_eq!(owner.status, StatusCode::OK);
    let admin = send(
        &router,
        provider_request(Method::GET, path, "", &master_caller(), "dev-call"),
    )
    .await;
    assert_eq!(admin.status, StatusCode::OK);
}

async fn admin_reaches_managed_provider_id(
    server: &Arc<ServerState>,
    managed: &str,
    caller: &AuthContext,
) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    let (state, _recorder) = read_state(server, completion_default(), processor, no_cache_store());
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}");
    let request = provider_request(Method::GET, &path, MODEL_BODY, caller, "dev-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::OK);
    let calls = fake.calls();
    assert_eq!(
        text_at(&calls[0].data, "response_id").as_deref(),
        Some("resp_ok")
    );
    assert!(
        answer
            .json()
            .get("id")
            .and_then(JsonValue::as_str)
            .is_some()
    );
}

pub(super) async fn compatibility_deviations() {
    let server = state_for(&master_config());
    let (caller_a, caller_b) = owner_callers();
    let managed = managed_id(&server, &caller_a.principal);
    foreign_provider_id_denied(&server, &managed, &caller_b).await;
    foreign_polling_record_denied(&server, &caller_b).await;
    missing_polling_record_is_404(&server, &caller_b).await;
    owner_and_admin_reach_polling(&server, &caller_a).await;
    admin_reaches_managed_provider_id(&server, &managed, &master_caller()).await;
}

#[tokio::test]
async fn read_hooks_denied_foreign_id_releases_the_admitted_call() {
    let server = state_for(&master_config());
    production_hooks(&server, Vec::new(), Vec::new()).await;
    let (owner, stranger) = owner_callers();
    let managed = managed_id(&server, &owner.principal);
    let limiter = server.shared.proxy_logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("dev-call"));
    foreign_provider_id_denied(&server, &managed, &stranger).await;
    drain_tasks(&server).await;
    assert!(limiter.stashes.is_empty());
}
