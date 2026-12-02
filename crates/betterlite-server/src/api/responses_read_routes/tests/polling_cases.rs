#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_poll_state::access::PollAccess;
use betterlite_core::api::responses_poll_state::error::PollingError;
use betterlite_core::api::responses_poll_state::record::PolledResponse;
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;
use betterlite_models::decisions::Json;

use super::harness::{
    Answer, FakeProcessor, FakeReply, MODEL_BODY, MemoryCache, bare_request, config, detail_text,
    error_member, managed_id, master_config, memory_store, no_cache_store, op_kinds, parse_json,
    permission_error_is, polled_response, polling_router, provider_request, read_state, record_for,
    rejected_request, router_for, send, text_at,
};
use crate::api::responses_read_routes::processor::ResponsesProcessor;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::routes::tests::state_for;
use crate::state::ServerState;

struct FalseStore;

#[async_trait]
impl PollingRouteStore for FalseStore {
    fn cache_configured(&self) -> bool {
        true
    }

    async fn read(
        &self,
        polling_id: &str,
        _access: PollAccess<'_>,
    ) -> Result<Option<PolledResponse>, PollingError> {
        Ok(Some(polled_response(polling_id, "queued")))
    }

    async fn delete(&self, _polling_id: &str) -> Result<bool, PollingError> {
        Ok(false)
    }

    async fn cancel(
        &self,
        _polling_id: &str,
        _access: PollAccess<'_>,
    ) -> Result<bool, PollingError> {
        Ok(false)
    }
}

fn polling_caller() -> AuthContext {
    caller_through_key_stage(r#"{"user_id":"user-a","team_id":"team_a"}"#)
}

fn owner_callers() -> (AuthContext, AuthContext) {
    let caller_a = caller_through_key_stage(r#"{"user_id":"user-a","team_id":"team_a"}"#);
    let caller_b = caller_through_key_stage(r#"{"user_id":"user-b","team_id":"team_b"}"#);
    (caller_a, caller_b)
}

async fn poll_request(
    router: &Router,
    method: Method,
    id: &str,
    suffix: &str,
    caller: &AuthContext,
) -> Answer {
    let path = format!("/v1/responses/{id}{suffix}");
    let request = provider_request(method, &path, "", caller, "poll-call");
    send(router, request).await
}

fn seeded_cache(id: &str) -> Arc<MemoryCache> {
    let cache = Arc::new(MemoryCache::default());
    cache.seed(id, &record_for(id, "in_progress"));
    cache
}

async fn polling_get_record(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = seeded_cache("litellm_poll_get");
    let (router, fake) = seeded_polling_router(server, &cache);
    let answer = poll_request(&router, Method::GET, "litellm_poll_get", "", caller).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.json(),
        parse_json(
            r#"{"id":"litellm_poll_get","object":"response","status":"in_progress","output":[]}"#
        )
    );
    assert_eq!(op_kinds(&cache), vec![String::from("read")]);
    assert!(cache.stored("litellm_poll_get").is_some());
    assert!(fake.calls().is_empty());
}

fn seeded_polling_router(
    server: &Arc<ServerState>,
    cache: &Arc<MemoryCache>,
) -> (Router, Arc<FakeProcessor>) {
    polling_router(server, memory_store(Arc::clone(cache)))
}

async fn polling_get_aliases(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = seeded_cache("litellm_poll_alias");
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    for path in [
        "/responses/litellm_poll_alias",
        "/openai/v1/responses/litellm_poll_alias",
    ] {
        let answer = send_poll_path(&router, Method::GET, path, caller).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(
            answer.json().get("status").and_then(JsonValue::as_str),
            Some("in_progress")
        );
    }
    assert_eq!(
        op_kinds(&cache),
        vec![String::from("read"), String::from("read")]
    );
}

async fn send_poll_path(
    router: &Router,
    method: Method,
    path: &str,
    caller: &AuthContext,
) -> Answer {
    send(
        router,
        provider_request(method, path, "", caller, "poll-call"),
    )
    .await
}

async fn assert_polling_error(
    router: &Router,
    caller: &AuthContext,
    id: &str,
    status: StatusCode,
    detail: &str,
) {
    let answer = poll_request(router, Method::GET, id, "", caller).await;
    assert_eq!(answer.status, status);
    assert_eq!(detail_text(&answer), detail);
    assert!(answer.json().get("error").is_none());
}

pub(super) enum PollingSuite {
    Get,
    Mutations,
}

async fn delete_reads_then_deletes(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = seeded_cache("litellm_poll_mutate");
    let (router, fake) = seeded_polling_router(server, &cache);
    let answer = poll_request(&router, Method::DELETE, "litellm_poll_mutate", "", caller).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.json(),
        parse_json(r#"{"id":"litellm_poll_mutate","object":"response","deleted":true}"#)
    );
    assert_eq!(
        op_kinds(&cache),
        vec![String::from("read"), String::from("delete")]
    );
    assert!(cache.stored("litellm_poll_mutate").is_none());
    assert!(fake.calls().is_empty());
}

async fn assert_cancel_reread(
    server: &Arc<ServerState>,
    caller: &AuthContext,
    id: &str,
    cache: Arc<MemoryCache>,
    vanishes: bool,
) {
    cache.seed(id, &record_for(id, "in_progress"));
    let (answer, cache) = cancel_answer(server, caller, id, cache).await;
    assert_eq!(answer.status, StatusCode::OK);
    if vanishes {
        assert_eq!(answer.json(), JsonValue::Null);
        let written = cache.last_write().expect("the cancel write");
        assert_eq!(
            written.public().get("status"),
            Some(&Json::Text(String::from("cancelled")))
        );
    } else {
        assert_eq!(
            answer.json().get("status").and_then(JsonValue::as_str),
            Some("cancelled")
        );
        assert_eq!(
            op_kinds(&cache),
            vec![
                String::from("read"),
                String::from("read"),
                String::from("write"),
                String::from("read")
            ]
        );
        let stored = cache.stored(id).expect("the record");
        assert_eq!(
            stored.public().get("status"),
            Some(&Json::Text(String::from("cancelled")))
        );
    }
}

async fn cancel_answer(
    server: &Arc<ServerState>,
    caller: &AuthContext,
    id: &str,
    cache: Arc<MemoryCache>,
) -> (Answer, Arc<MemoryCache>) {
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    let answer = poll_request(&router, Method::POST, id, "/cancel", caller).await;
    (answer, cache)
}

async fn assert_mutation_errors(
    router: &Router,
    caller: &AuthContext,
    delete_id: &str,
    cancel_id: &str,
    status: StatusCode,
    delete_detail: &str,
    cancel_detail: &str,
) {
    for (method, id, suffix, detail) in [
        (Method::DELETE, delete_id, "", delete_detail),
        (Method::POST, cancel_id, "/cancel", cancel_detail),
    ] {
        let answer = poll_request(router, method, id, suffix, caller).await;
        assert_eq!(answer.status, status);
        assert_eq!(detail_text(&answer), detail);
    }
}

pub(super) async fn polling_http_cases(suite: PollingSuite) {
    let server = state_for(&config(""));
    let caller = polling_caller();
    match suite {
        PollingSuite::Get => {
            polling_get_record(&server, &caller).await;
            polling_get_aliases(&server, &caller).await;
            let (missing_router, _fake) =
                polling_router(&server, memory_store(Arc::new(MemoryCache::default())));
            assert_polling_error(
                &missing_router,
                &caller,
                "litellm_poll_missing",
                StatusCode::NOT_FOUND,
                "Polling response litellm_poll_missing not found or expired",
            )
            .await;
            let (uncached_router, _fake) = polling_router(&server, no_cache_store());
            assert_polling_error(
                &uncached_router,
                &caller,
                "litellm_poll_absent",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Redis cache not configured. Polling requires Redis.",
            )
            .await;
        }
        PollingSuite::Mutations => {
            delete_reads_then_deletes(&server, &caller).await;
            assert_cancel_reread(
                &server,
                &caller,
                "litellm_poll_cancel",
                Arc::new(MemoryCache::default()),
                false,
            )
            .await;
            assert_cancel_reread(
                &server,
                &caller,
                "litellm_poll_vanish",
                Arc::new(MemoryCache::vanishing()),
                true,
            )
            .await;
            let (failed_router, _fake) = polling_router(&server, Arc::new(FalseStore));
            assert_mutation_errors(
                &failed_router,
                &caller,
                "litellm_poll_false",
                "litellm_poll_false",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete polling response",
                "Failed to cancel polling response",
            )
            .await;
            let (uncached_router, _fake) = polling_router(&server, no_cache_store());
            assert_mutation_errors(
                &uncached_router,
                &caller,
                "litellm_poll_nocache",
                "litellm_poll_nocache",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Redis cache not configured.",
                "Redis cache not configured.",
            )
            .await;
            let (missing_router, _fake) =
                polling_router(&server, memory_store(Arc::new(MemoryCache::default())));
            assert_mutation_errors(
                &missing_router,
                &caller,
                "litellm_poll_delete_missing",
                "litellm_poll_cancel_missing",
                StatusCode::NOT_FOUND,
                "Polling response litellm_poll_delete_missing not found",
                "Polling response litellm_poll_cancel_missing not found",
            )
            .await;
        }
    }
}

async fn provider_denials(
    server: &Arc<ServerState>,
    managed: &str,
    cache: &Arc<MemoryCache>,
    caller: &AuthContext,
) {
    let cases = [
        (Method::GET, ""),
        (Method::DELETE, ""),
        (Method::POST, "/cancel"),
        (Method::GET, "/input_items"),
    ];
    for (method, suffix) in cases {
        let path = format!("/v1/responses/{managed}{suffix}");
        let fake = FakeProcessor::new(FakeReply::Get);
        let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
        let (state, recorder) = read_state(
            server,
            ModelDefaults::default(),
            processor,
            memory_store(Arc::clone(cache)),
        );
        let router = router_for(state);
        let request = provider_request(method, &path, MODEL_BODY, caller, "deny-call");
        let answer = send(&router, request).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
        permission_error_is(&answer.json());
        assert_eq!(
            answer.header("x-litellm-call-id").as_deref(),
            Some("deny-call")
        );
        assert!(fake.calls().is_empty(), "{path}");
        assert_eq!(recorder.calls().len(), 1, "{path}");
    }
    assert!(
        cache.ops().is_empty(),
        "a denied provider id never touches Redis"
    );
    assert!(cache.stored("litellm_poll_owned").is_some());
}

async fn same_owner_provider_success(
    server: &Arc<ServerState>,
    managed: &str,
    caller: &AuthContext,
) {
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (state, _recorder) = read_state(
        server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let router = router_for(state);
    let path = format!("/v1/responses/{managed}");
    let request = provider_request(Method::GET, &path, MODEL_BODY, caller, "owner-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, StatusCode::OK);
    let calls = fake.calls();
    assert_eq!(
        text_at(&calls[0].data, "response_id").as_deref(),
        Some("resp_ok")
    );
}

async fn polling_denials(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = seeded_cache("litellm_poll_owned");
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    let cases = [
        (Method::GET, "/v1/responses/litellm_poll_owned"),
        (Method::DELETE, "/v1/responses/litellm_poll_owned"),
        (Method::POST, "/v1/responses/litellm_poll_owned/cancel"),
    ];
    for (method, path) in cases {
        let answer = send_poll_path(&router, method, path, caller).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
        permission_error_is(&answer.json());
        assert!(
            cache.stored("litellm_poll_owned").is_some(),
            "a denied mutation leaves the record"
        );
    }
}

async fn polling_owner_success(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = seeded_cache("litellm_poll_owned");
    let (router, _fake) = polling_router(server, memory_store(Arc::clone(&cache)));
    assert_poll_result(
        &router,
        caller,
        Method::GET,
        "",
        "litellm_poll_owned",
        StatusCode::OK,
        "in_progress",
    )
    .await;
    assert_poll_result(
        &router,
        caller,
        Method::POST,
        "/cancel",
        "litellm_poll_owned",
        StatusCode::OK,
        "cancelled",
    )
    .await;
    owner_delete(&router, &cache, caller).await;
}

async fn assert_poll_result(
    router: &Router,
    caller: &AuthContext,
    method: Method,
    suffix: &str,
    id: &str,
    expected_status: StatusCode,
    expected: &str,
) {
    let answer = poll_request(router, method, id, suffix, caller).await;
    assert_eq!(answer.status, expected_status);
    if expected_status.is_success() {
        assert_eq!(
            answer.json().get("status").and_then(JsonValue::as_str),
            Some(expected)
        );
    } else {
        assert_eq!(detail_text(&answer), expected);
    }
}

async fn owner_delete(router: &Router, cache: &Arc<MemoryCache>, caller: &AuthContext) {
    let delete = send(
        router,
        provider_request(
            Method::DELETE,
            "/v1/responses/litellm_poll_owned",
            "",
            caller,
            "owner-call",
        ),
    )
    .await;
    assert_eq!(delete.status, StatusCode::OK);
    assert!(cache.stored("litellm_poll_owned").is_none());
}

async fn polling_missing_state(server: &Arc<ServerState>, caller: &AuthContext) {
    let cache = Arc::new(MemoryCache::default());
    let (router, _fake) = polling_router(server, memory_store(cache));
    assert_poll_result(
        &router,
        caller,
        Method::GET,
        "",
        "litellm_poll_absent",
        StatusCode::NOT_FOUND,
        "Polling response litellm_poll_absent not found or expired",
    )
    .await;
    assert_poll_result(
        &router,
        caller,
        Method::DELETE,
        "",
        "litellm_poll_absent",
        StatusCode::NOT_FOUND,
        "Polling response litellm_poll_absent not found",
    )
    .await;
    assert_poll_result(
        &router,
        caller,
        Method::POST,
        "/cancel",
        "litellm_poll_absent",
        StatusCode::NOT_FOUND,
        "Polling response litellm_poll_absent not found",
    )
    .await;
}

pub(super) async fn polling_owner_denial() {
    let server = state_for(&master_config());
    let (caller_a, caller_b) = owner_callers();
    let managed = managed_id(&server, &caller_a.principal);
    let cache = Arc::new(MemoryCache::default());
    cache.seed(
        "litellm_poll_owned",
        &record_for("litellm_poll_owned", "in_progress"),
    );
    provider_denials(&server, &managed, &cache, &caller_b).await;
    same_owner_provider_success(&server, &managed, &caller_a).await;
    polling_denials(&server, &caller_b).await;
    polling_owner_success(&server, &caller_a).await;
    polling_missing_state(&server, &caller_b).await;
}

fn anonymous_routes() -> [(Method, &'static str); 5] {
    [
        (Method::GET, "/v1/responses/resp_auth"),
        (Method::DELETE, "/v1/responses/resp_auth"),
        (Method::POST, "/v1/responses/resp_auth/cancel"),
        (Method::GET, "/v1/responses/resp_auth/input_items"),
        (Method::GET, "/v1/responses/litellm_poll_auth"),
    ]
}

fn assert_missing_key(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let body = answer.json();
    assert_eq!(
        error_member(&body, "type"),
        JsonValue::String(String::from("authentication_error"))
    );
    assert_eq!(
        error_member(&body, "param"),
        JsonValue::String(String::from("None"))
    );
    assert_eq!(
        error_member(&body, "code"),
        JsonValue::String(String::from("401"))
    );
    assert_eq!(
        body.get("error").and_then(|error| error.get("message")),
        Some(&JsonValue::String(String::from(
            "Authentication Error, No api key passed in."
        )))
    );
    assert!(answer.header("x-litellm-call-id").is_none());
}

async fn auth_probe(router: &Router, with_header: bool) {
    for (method, path) in anonymous_routes() {
        let request = if with_header {
            rejected_request(method, path)
        } else {
            bare_request(method, path)
        };
        let answer = send(router, request).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_missing_key(&answer);
    }
}

pub(super) async fn authentication() {
    let server = state_for(&master_config());
    let cache = Arc::new(MemoryCache::default());
    cache.seed(
        "litellm_poll_auth",
        &record_for("litellm_poll_auth", "in_progress"),
    );
    let fake = FakeProcessor::new(FakeReply::Get);
    let processor: Arc<dyn ResponsesProcessor> = Arc::clone(&fake);
    let (state, _recorder) = read_state(
        &server,
        ModelDefaults::default(),
        processor,
        memory_store(Arc::clone(&cache)),
    );
    let router = router_for(state);
    auth_probe(&router, false).await;
    auth_probe(&router, true).await;
    assert!(fake.calls().is_empty());
    assert!(cache.ops().is_empty());
}
