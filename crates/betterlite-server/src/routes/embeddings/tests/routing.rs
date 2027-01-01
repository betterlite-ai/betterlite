use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::{Extension, Router, http::StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{error::FixtureError, reply::reply, server::serve};
use betterlite_router::cooldown_decisions::config::cooldown_settings;
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::record::CooldownRecord;
use betterlite_router::cooldown_state::shared::{CooldownWriteFuture, SharedCooldowns};
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::routing_read_batch::local::DEFAULT_LOCAL_TTL_SECONDS;
use betterlite_router::routing_read_batch::store::BatchReadFuture;
use betterlite_router::routing_state_store::test_support::FakeRedis;
use betterlite_router::routing_value_store::RouteKey;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use futures_util::future::join;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{
    EMBEDDING_ANSWER, ErrorEnvelope, HUB, MockEmbeddingReply, RESERVED, adapters, assert_mock,
    caller_through_key_stage, config_for, exchange, installed, litellm_text, post, recorder,
    with_refresh,
};
use crate::proxy_router::tests::router_over;
use crate::routes::tests::executor_and_shared;
use crate::routing::io_token_limits::Runtime;
use crate::state::ServerState;

const GLOBAL: &str = "- {model_name: 'emb-*', model_info: {id: global}, litellm_params: {model: 'huggingface/org/*', weight: 0, mock_response: [1]}}";
const PRIVATE: &str = "- {model_name: internal, model_info: {id: private, team_id: blue, team_public_model_name: served}, litellm_params: {model: huggingface/org/team, weight: 1, mock_response: [2]}}";
const RED: &str = r#"{"team_id":"red"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
const SERVED: &str = r#"{"model":"served","input":"hello"}"#;
const DEFAULT_SPARE: &str = "router_settings: {fallbacks: [{'*': [spare]}]}";
const LIMITED: &str = "rate_limit_error";
const COOLING: &str = "all_deployments_in_cooldown";

fn catalog_state(startup: &str, rows: &str, settings: &str) -> Arc<ServerState> {
    let config = config_for(&format!("model_list:\n{startup}\n{settings}"));
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let entries = serde_saphyr::from_str(rows).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)))
}

fn catalog_app(rows: &str, settings: &str, auth: &str) -> Router {
    let state = catalog_state(rows, rows, settings);
    adapters::routes(state).layer(Extension(caller_through_key_stage(auth)))
}

#[rstest]
#[case::other_team(RED)]
#[case::teamless("{}")]
#[tokio::test]
async fn routing_group_excludes_other_teams(#[case] auth: &str) {
    let global = GLOBAL
        .replace("emb-*", "regular")
        .replace("org/*", "org/global");
    let rows = format!("{global}\n{PRIVATE}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [regular, internal], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, auth);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "global",
        &[1.0_f64],
    )
    .await;
}

#[tokio::test]
async fn promoted_openai_standby_drops_its_startup_mock() {
    let upstream = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let startup = format!(
        "- model_name: emb
  model_info: {{id: standby}}
  litellm_params: {{model: openai/embed, api_base: http://{}/v1, api_key: own, weight: 0, mock_response: [9]}}",
        upstream.address
    );
    let live = startup.replace("weight: 0, mock_response: [9]", "weight: 1");
    let app = adapters::routes(installed(&startup, &live));
    let body = post(app, adapters::TEXT, StatusCode::OK).await;
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/embeddings HTTP/1.1"
    );
    let result: MockEmbeddingReply = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.data[0].embedding, [0.1_f64]);
}

async fn assert_exhausted(live: &str, settings: &str, seconds: &str, retry_after: Option<&str>) {
    let startup =
        "- {model_name: emb, litellm_params: {model: openai/embedding, mock_response: [1]}}";
    let state = catalog_state(startup, live, settings);
    let (port, asked) = recorder(true);
    let app = with_refresh(state, port).layer(Extension(caller_through_key_stage("{}")));
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert!(asked().is_empty());
    assert_eq!(
        headers
            .get("retry-after")
            .map(|value| value.to_str().unwrap()),
        retry_after
    );
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    let error = &envelope["error"];
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(&format!(
        "Try again in {seconds} seconds. Passed model=emb."
    )));
    assert!(message.contains("pre-call-checks=false, cooldown_list=[]"));
    assert_eq!(error["type"], "rate_limit_error");
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "429");
}

#[tokio::test]
async fn screened_pool_cannot_reuse_startup_mock() {
    let live = PRIVATE.replace("model_name: internal", "model_name: emb");
    assert_exhausted(&live, "", "5.0", Some("5")).await;
    assert_exhausted(
        &live,
        "router_settings: {cooldown_time: 7.25}",
        "7.25",
        Some("8"),
    )
    .await;
    assert_exhausted(&live, "router_settings: {cooldown_time: 0}", "0.0", None).await;
    let settings = "router_settings: {cooldown_time: 7.25}";
    let mut state = catalog_state(PRIVATE, &live, settings);
    Arc::get_mut(&mut state).unwrap().token_limits = None;
    exhausted(&state, "emb", "8", LIMITED).await;
}

fn private(group: &str, id: &str) -> String {
    PRIVATE
        .replace("internal", group)
        .replace("id: private", &format!("id: '{id}'"))
}

async fn cool(runtime: &Runtime, id: &str, seconds: f64) {
    let cache = &runtime.cooldowns.cooldowns;
    cache.add(id, "limited", 429, Some(seconds)).await.unwrap();
}

async fn exhausted(state: &Arc<ServerState>, group: &str, delay: &str, kind: &str) -> String {
    let app = adapters::routes(Arc::clone(state)).layer(Extension(caller_through_key_stage("{}")));
    let body = adapters::TEXT.replace("emb", group);
    let (headers, answer) = exchange(app, &body, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(headers["retry-after"], delay);
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    let error = &envelope["error"];
    assert_eq!(error["type"], kind);
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "429");
    error["message"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn virtual_group_delay() {
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [internal], routing_strategy: simple-shuffle}";
    let state = catalog_state(PRIVATE, PRIVATE, settings);
    cool(state.token_limits.as_ref().unwrap(), "private", 37.0_f64).await;
    let message = exhausted(&state, "group", "5", LIMITED).await;
    assert!(message.contains("Passed model=group."));
    assert!(message.contains(r#"cooldown_list=["private"]"#));
}

#[tokio::test]
async fn named_group_minimum() {
    let named = [
        private("emb", "one"),
        private("emb", "two"),
        private("emb", "three"),
    ]
    .join("\n");
    let settings = "router_settings: {enable_pre_call_checks: true}";
    let state = catalog_state(PRIVATE, &format!("{named}\n{PRIVATE}"), settings);
    let runtime = state.token_limits.as_ref().unwrap();
    cool(runtime, "one", 37.0_f64).await;
    cool(runtime, "two", 29.0_f64).await;
    cool(runtime, "three", 41.0_f64).await;
    cool(runtime, "private", 11.0_f64).await;
    let message = exhausted(&state, "emb", "29", COOLING).await;
    assert!(message.contains("All deployments for selected model are in cooldown."));
    assert!(message.contains("Passed model=emb. pre-call-checks=true"));
    assert!(message.contains(r#"cooldown_list=["one", "two", "three", "private"]"#));
}

async fn replicas(rows: &str, interval: Option<f64>) -> (FakeRedis, Arc<ServerState>, Runtime) {
    let redis = FakeRedis::try_start().await.unwrap();
    let port = redis.port();
    let settings = format!("router_settings: {{redis_host: 127.0.0.1, redis_port: {port}}}");
    let mut reader = catalog_state(PRIVATE, rows, &settings);
    let state = Arc::get_mut(&mut reader).unwrap();
    let config = &mut state.config;
    if let Some(seconds) = interval {
        config.sections.cooldown_state.read_interval_seconds = seconds;
    }
    let mut writer = Runtime::new(config, Arc::clone(&state.shared.router)).unwrap();
    // Keep requests inside the read interval and make remaining time differ from the stored delay.
    let runtime = state.token_limits.as_mut().unwrap();
    let caches = |replica: &Runtime, now| {
        RouterCaches::new(config, replica.io.remote.clone(), Arc::new(move || now)).unwrap()
    };
    writer.cooldowns = caches(&writer, 0.0_f64).cooldowns;
    runtime.cooldowns = caches(runtime, 3.0_f64).cooldowns;
    (redis, reader, writer)
}

#[tokio::test]
async fn shared_cooldown_backfill() {
    let rows = [private("emb", "one"), private("other", "expired")].join("\n");
    let (_redis, reader, writer) = replicas(&rows, None).await;
    cool(&writer, "one", 37.0_f64).await;
    cool(&writer, "expired", 3.0_f64).await;
    let ids = ["one".to_owned(), "expired".to_owned()];
    let service = &reader.token_limits.as_ref().unwrap().cooldowns;
    assert!(service.local_cooling_ids(&ids).unwrap().is_empty());
    let message = exhausted(&reader, "emb", "37", COOLING).await;
    assert!(message.contains(r#"cooldown_list=["one"]"#));
    assert_eq!(service.local_cooling_ids(&ids).unwrap(), ["one"]);
}

#[tokio::test]
async fn skewed_cooldown_clocks() {
    let rows = [private("emb", "one"), private("other", "two")].join("\n");
    let (_redis, reader, mut writer) = replicas(&rows, None).await;
    cool(&writer, "one", 4.0_f64).await;
    // The writer moves past the first deadline while the reader is still at second three.
    let remote = writer.io.remote.clone();
    writer.cooldowns = RouterCaches::new(&reader.config, remote, Arc::new(|| 5.0_f64))
        .unwrap()
        .cooldowns;
    cool(&writer, "two", 37.0_f64).await;

    let message = exhausted(&reader, "emb", "4", COOLING).await;
    assert!(message.contains(r#"cooldown_list=["one", "two"]"#));
    let cache = &reader.token_limits.as_ref().unwrap().cooldowns.cooldowns;
    let ids = ["one".to_owned(), "two".to_owned()];
    assert_eq!(
        cache.local_expiries(&ids).unwrap(),
        [Some(4.0_f64), Some(42.0_f64)]
    );
    // The unrelated record's later timestamp must not prune the named entry when its TTL is corrected.
    let second = exhausted(&reader, "emb", "4", COOLING).await;
    assert!(second.contains(r#"cooldown_list=["one", "two"]"#));
    assert_eq!(cache.local_expiries(&ids[..1]).unwrap(), [Some(4.0_f64)]);
}

#[rstest]
#[case::throttled(60.0_f64, "5", LIMITED)]
#[case::immediate(0.0_f64, "37", COOLING)]
#[tokio::test]
async fn remote_write_after_miss(#[case] interval: f64, #[case] delay: &str, #[case] kind: &str) {
    let (_redis, reader, writer) = replicas(&private("emb", "one"), Some(interval)).await;
    exhausted(&reader, "emb", "5", LIMITED).await;
    cool(&writer, "one", 37.0_f64).await;
    exhausted(&reader, "emb", delay, kind).await;
}

#[tokio::test]
async fn active_remote_overwrite() {
    let (_redis, reader, writer) = replicas(&private("emb", "a"), Some(0.0_f64)).await;
    cool(&writer, "a", 37.0_f64).await;
    exhausted(&reader, "emb", "37", COOLING).await;
    cool(&writer, "a", 11.0_f64).await;
    exhausted(&reader, "emb", "37", COOLING).await;
}

#[tokio::test]
async fn cross_group_reservation() {
    let rows = [private("emb", "one"), private("other", "two")].join("\n");
    let (_redis, reader, writer) = replicas(&rows, None).await;
    exhausted(&reader, "emb", "5", LIMITED).await;
    cool(&writer, "two", 37.0_f64).await;
    exhausted(&reader, "other", "5", LIMITED).await;
}

async fn oversized(group: &str, kind: &str) {
    let rows = [private(group, &"x".repeat(1024)), private("emb", "one")].join("\n");
    let (_redis, reader, writer) = replicas(&rows, None).await;
    cool(&writer, "one", 37.0_f64).await;
    exhausted(&reader, "emb", "37", kind).await;
}

#[tokio::test]
async fn unrelated_oversized_id() {
    oversized("other", COOLING).await;
}

#[tokio::test]
async fn named_oversized_id() {
    oversized("emb", LIMITED).await;
}

fn large_ids(count: u16) -> Vec<String> {
    let mut ids: Vec<_> = (0..count).map(|index| format!("z{index}")).collect();
    ids.push("a".to_owned());
    ids
}

async fn large_pool(
    ids: &[String],
    sole_member: Option<&str>,
) -> (FakeRedis, Arc<ServerState>, Runtime) {
    let mut rows = Vec::new();
    for id in ids {
        let group = if sole_member.is_none_or(|member| member == id) {
            "emb"
        } else {
            "other"
        };
        rows.push(private(group, id));
    }
    replicas(&rows.join("\n"), None).await
}

async fn fill(writer: &Runtime, ids: &[String], shortest: Option<&str>) {
    for id in ids {
        let seconds = if shortest == Some(id.as_str()) {
            11.0_f64
        } else {
            37.0_f64
        };
        cool(writer, id, seconds).await;
    }
}

#[tokio::test]
async fn last_shared_cooldown() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some("a")).await;
    fill(&writer, &ids, None).await;
    exhausted(&reader, "emb", "37", COOLING).await;
}

#[tokio::test]
async fn repeated_shared_cooldown() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some("a")).await;
    fill(&writer, &ids, None).await;
    exhausted(&reader, "emb", "37", COOLING).await;
    exhausted(&reader, "emb", "37", COOLING).await;
}

#[tokio::test]
async fn shortest_after_eviction() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, None).await;
    fill(&writer, &ids, Some("a")).await;
    exhausted(&reader, "emb", "11", LIMITED).await;
    exhausted(&reader, "emb", "11", LIMITED).await;
}

#[rstest]
#[case::evicted_named(Some("z0"), None, "5", LIMITED)]
#[case::middle_minimum(None, Some("z130"), "11", LIMITED)]
#[case::sole_middle(Some("z130"), Some("z130"), "11", COOLING)]
#[case::sole_penultimate(Some("z199"), Some("z199"), "11", COOLING)]
#[tokio::test]
async fn repeat_after_backfill(
    #[case] sole: Option<&str>,
    #[case] shortest: Option<&str>,
    #[case] delay: &str,
    #[case] kind: &str,
) {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, sole).await;
    fill(&writer, &ids, shortest).await;
    exhausted(&reader, "emb", delay, kind).await;
    exhausted(&reader, "emb", delay, kind).await;
}

#[rstest]
#[case::full("z1", true)]
#[case::sparse("z0", false)]
#[tokio::test]
async fn catalog_backfill_window(#[case] named: &str, #[case] full: bool) {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some(named)).await;
    if full {
        fill(&writer, &ids, None).await;
    } else {
        cool(&writer, named, 37.0_f64).await;
    }
    exhausted(&reader, "emb", "37", COOLING).await;
    let service = &reader.token_limits.as_ref().unwrap().cooldowns;
    let active = service.local_cooling_ids(&ids).unwrap();
    if full {
        assert_eq!(active, &ids[1..]);
    } else {
        assert_eq!(active, [named]);
    }
}

#[tokio::test]
async fn full_results_after_backfill() {
    // At interval zero, each error-handler read has 200 local hits and 201 shared hits.
    let ids = large_ids(400);
    let rows: Vec<_> = ids.iter().map(|id| private("emb", id)).collect();
    let (_redis, reader, writer) = replicas(&rows.join("\n"), Some(0.0_f64)).await;
    fill(&writer, &ids, Some("z0")).await;
    let message = exhausted(&reader, "emb", "11", COOLING).await;
    assert!(message.contains(&format!("cooldown_list={ids:?}")));
}

struct DelayedRead {
    store: StoreCooldowns,
    key: &'static str,
    millis: AtomicU32,
    pending: Notify,
    resume: Notify,
}

impl DelayedRead {
    async fn finish_at(&self, millis: u32) {
        self.pending.notified().await;
        self.millis.store(millis, Ordering::SeqCst);
        self.resume.notify_one();
    }
}

impl SharedCooldowns for DelayedRead {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        Box::pin(async move {
            let result = self.store.batch_read(keys).await;
            if keys.iter().any(|key| key.as_ref() == self.key) {
                self.pending.notify_one();
                self.resume.notified().await;
            }
            result
        })
    }

    fn write<'store>(
        &'store self,
        key: &'store RouteKey,
        record: &'store CooldownRecord,
        ttl_seconds: f64,
    ) -> CooldownWriteFuture<'store> {
        self.store.write(key, record, ttl_seconds)
    }
}

fn delay_read(
    reader: &mut Arc<ServerState>,
    start_millis: u32,
    key: &'static str,
) -> Arc<DelayedRead> {
    let state = Arc::get_mut(reader).unwrap();
    let sections = &state.config.sections;
    let settings = cooldown_settings(
        &sections.cooldown_state,
        sections.cooldown_decisions.cooldown_time,
    );
    let runtime = state.token_limits.as_mut().unwrap();
    let delayed = Arc::new(DelayedRead {
        store: StoreCooldowns {
            store: runtime.io.remote.clone(),
        },
        key,
        millis: AtomicU32::new(start_millis),
        pending: Notify::new(),
        resume: Notify::new(),
    });
    let service = Arc::get_mut(&mut runtime.cooldowns).unwrap();
    let clock = Arc::clone(&delayed);
    let shared = Arc::clone(&delayed);
    service.cooldowns = CooldownCache::new(
        &settings,
        shared,
        Arc::new(move || {
            let millis = u64::from(clock.millis.load(Ordering::SeqCst));
            Duration::from_millis(millis).as_secs_f64()
        }),
    );
    delayed
}

#[tokio::test]
async fn concurrent_catalog_reservation() {
    let ids = large_ids(200);
    let (_redis, mut reader, writer) = large_pool(&ids, Some("a")).await;
    let delayed = delay_read(&mut reader, 0, "deployment:z0:cooldown");
    cool(&writer, "a", 37.0_f64).await;
    let concurrent = async {
        delayed.pending.notified().await;
        exhausted(&reader, "emb", "5", LIMITED).await;
        delayed.resume.notify_one();
    };
    let first = exhausted(&reader, "emb", "37", COOLING);
    timeout(Duration::from_secs(10), join(first, concurrent))
        .await
        .unwrap();
}

#[tokio::test]
async fn expires_during_shared_read() {
    let ids = large_ids(200);
    let (_redis, mut reader, writer) = large_pool(&ids, Some("z0")).await;
    let delayed = delay_read(&mut reader, 2_850, "deployment:a:cooldown");
    cool(&writer, "z0", 3.0_f64).await;
    cool(&writer, "a", 37.0_f64).await;
    let reads = CooldownReads {
        service: Arc::clone(&reader.token_limits.as_ref().unwrap().cooldowns),
    };
    assert_eq!(reads.cooling(&ids[..1]).await, ["z0"]);
    let response = exhausted(&reader, "emb", "5", LIMITED);
    let (message, ()) = timeout(
        Duration::from_secs(10),
        join(response, delayed.finish_at(3_000)),
    )
    .await
    .unwrap();
    assert!(message.contains(r#"cooldown_list=["a"]"#));
}

#[tokio::test]
async fn named_batch_keeps_local_hit() {
    let rows = [private("emb", "one"), private("emb", "missing")].join("\n");
    let (_redis, mut reader, writer) = replicas(&rows, Some(0.05_f64)).await;
    let delayed = delay_read(&mut reader, 10_850, "deployment:missing:cooldown");
    cool(&writer, "one", 11.0_f64).await;
    let reads = CooldownReads {
        service: Arc::clone(&reader.token_limits.as_ref().unwrap().cooldowns),
    };
    assert_eq!(reads.cooling(&["one".to_owned()]).await, ["one"]);
    // The local hit is live when the named batch starts and expires before its miss returns.
    let advance = async {
        delayed.finish_at(10_950).await;
        delayed.finish_at(11_050).await;
        delayed.finish_at(11_150).await;
    };
    let response = exhausted(&reader, "emb", "11", LIMITED);
    let (message, ()) = timeout(Duration::from_secs(10), join(response, advance))
        .await
        .unwrap();
    assert!(message.contains("cooldown_list=[]"));
}

#[tokio::test]
async fn catalog_corrects_named_hit() {
    let rows = [private("emb", "one"), private("other", "missing")].join("\n");
    let (_redis, mut reader, writer) = replicas(&rows, Some(0.0_f64)).await;
    let delayed = delay_read(&mut reader, 0, "deployment:missing:cooldown");
    let cache = &reader.token_limits.as_ref().unwrap().cooldowns.cooldowns;
    let ids = ["one".to_owned()];
    let promote = async {
        // Publish after the first catalog miss so only the named lookup can promote this record.
        delayed.pending.notified().await;
        cool(&writer, "one", 37.0_f64).await;
        delayed.resume.notify_one();
        delayed.pending.notified().await;
        assert_eq!(
            cache.local_expiries(&ids).unwrap(),
            [Some(DEFAULT_LOCAL_TTL_SECONDS)]
        );
        delayed.resume.notify_one();
    };
    let response = exhausted(&reader, "emb", "37", COOLING);
    timeout(Duration::from_secs(10), join(response, promote))
        .await
        .unwrap();
    assert_eq!(cache.local_expiries(&ids).unwrap(), [Some(37.0_f64)]);
}

#[rstest]
#[case::reserved(RESERVED)]
#[case::paused("blocked: true")]
#[tokio::test]
async fn unavailable_public_and_active_private_exhaust_the_pool(#[case] condition: &str) {
    let private = PRIVATE.replace("model_name: internal", "model_name: emb");
    let public = format!(
        "- {{model_name: emb, model_info: {{id: public, {condition}}}, litellm_params: {{{HUB}}}}}"
    );
    assert_exhausted(&format!("{public}\n{private}"), "", "5.0", Some("5")).await;
}

#[rstest]
#[case::reservation(ADMIN, RESERVED)]
#[case::grant(
    r#"{"user_role":"proxy_admin","models":["allowed"]}"#,
    "access_groups: [other]"
)]
#[tokio::test]
async fn admin_checks_ambiguity_after_pool_restrictions(
    #[case] auth: &str,
    #[case] condition: &str,
) {
    let rows = format!(
        "- {{model_name: emb, model_info: {{id: first, team_id: red, {condition}}}, litellm_params: {{{HUB}}}}}
- {{model_name: emb, model_info: {{id: second, team_id: blue, access_groups: [allowed]}}, litellm_params: {{model: huggingface/org/team, mock_response: [2]}}}}"
    );
    let app = catalog_app(&rows, "", auth);
    assert_mock(app, adapters::TEXT, "second", &[2.0_f64]).await;
}

#[tokio::test]
async fn teamless_caller_only_reaches_public_embeddings_in_a_mixed_pool() {
    let rows = "- {model_name: emb, model_info: {id: public}, litellm_params: {model: openai/embed, weight: 0, mock_response: [1]}}
- {model_name: emb, model_info: {id: private, team_id: blue}, litellm_params: {model: openai/embed, weight: 1, mock_response: [2]}}
- {model_name: emb, model_info: {id: hub, team_id: blue}, litellm_params: {model: huggingface/org/embed, weight: 0, mock_response: [3]}}";
    let app = catalog_app(rows, "", "{}");
    assert_mock(app, adapters::TEXT, "public", &[1.0_f64]).await;
}

#[tokio::test]
async fn team_screening_keeps_the_weights_of_the_remaining_public_rows() {
    let rows = "- {model_name: emb, model_info: {id: first}, litellm_params: {model: huggingface/org/a, weight: 0, mock_response: [1]}}
- {model_name: emb, model_info: {id: private, team_id: blue}, litellm_params: {model: huggingface/org/b, weight: 1, mock_response: [2]}}
- {model_name: emb, model_info: {id: last}, litellm_params: {model: huggingface/org/c, weight: 1, mock_response: [3]}}";
    let app = catalog_app(rows, "", "{}");
    assert_mock(app, adapters::TEXT, "last", &[3.0_f64]).await;
}

#[tokio::test]
async fn shuffle_group_uses_literal_starred_member() {
    let upstream = serve(reply("200 OK", &[], adapters::FOUNDRY), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: emb-*, litellm_params: {{model: azure_ai/embed, api_key: own, api_base: 'http://{}'}}}}",
        upstream.address
    );
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: vectors, models: [emb-*], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, "{}");
    let body = r#"{"model":"vectors","input":"hello"}"#;
    let _answer = exchange(app, body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /embeddings HTTP/1.1");
    adapters::check_body(&sent.body, r#"{"model":"embed","input":"hello"}"#);
}

#[tokio::test]
async fn routing_group_resolves_a_members_team_public_name() {
    let global = GLOBAL
        .replace("emb-*", "served")
        .replace("org/*", "org/global")
        .replace("weight: 0", "weight: 1");
    let local = PRIVATE
        .replace("blue", "red")
        .replace("weight: 1", "weight: 0");
    let rows = format!("{global}\n{local}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [served], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, RED);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "private",
        &[2.0_f64],
    )
    .await;
}

#[tokio::test]
async fn priority_uses_the_team_public_member_name() {
    let local = PRIVATE
        .replace("blue", "red")
        .replace("weight: 1", "weight: 0");
    let spare = GLOBAL
        .replace("emb-*", "spare")
        .replace("org/*", "org/spare")
        .replace("weight: 0", "weight: 1");
    let rows = format!("{local}\n{spare}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [served, spare], routing_strategy: priority, model_priorities: {served: 1, spare: 2}}";
    let app = catalog_app(&rows, settings, RED);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "private",
        &[2.0_f64],
    )
    .await;
}

#[rstest]
#[case::global(GLOBAL, "global", 1.0_f64)]
#[case::team(&PRIVATE.replace("blue", "red").replace("served", "emb-*"), "private", 2.0_f64)]
#[case::global_before_team(&format!("{GLOBAL}\n{}", PRIVATE.replace("blue", "red").replace("served", "emb-*")), "global", 1.0_f64)]
#[tokio::test]
async fn wildcard_matches_dispatch(#[case] rows: &str, #[case] id: &str, #[case] vector: f64) {
    let app = catalog_app(rows, "", RED);
    let request = r#"{"model":"emb-item","input":"hello"}"#;
    assert_mock(app, request, id, &[vector]).await;
}

#[tokio::test]
async fn registered_team_pattern_name_uses_its_literal_deployment() {
    let rows = PRIVATE.replace("blue", "red").replace("served", "emb-*");
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "emb-*");
    assert_mock(app, &request, "private", &[2.0_f64]).await;
}

#[tokio::test]
async fn inferred_embedding_wildcard_dispatches_without_fallback() {
    let rows = "- {model_name: 'bedrock/*', model_info: {id: titan}, litellm_params: {model: 'bedrock/amazon.titan-embed-text-v2:0', mock_response: [1]}}
- {model_name: spare, model_info: {id: spare}, litellm_params: {model: huggingface/org/embed, mock_response: [2]}}";
    let app = catalog_app(rows, DEFAULT_SPARE, RED);
    let request = r#"{"model":"amazon.titan-embed-text-v2:0","input":"hello"}"#;
    assert_mock(app, request, "titan", &[1.0_f64]).await;
}

#[rstest]
#[case::teamless("{}", GLOBAL, false)]
#[case::other_team(RED, GLOBAL, false)]
#[case::viewer(r#"{"user_role":"proxy_admin_viewer"}"#, GLOBAL, false)]
#[case::paused("{}", &GLOBAL.replace("id: global", "id: global, blocked: true"), false)]
#[case::owner(r#"{"team_id":"blue"}"#, GLOBAL, true)]
#[case::admin(ADMIN, GLOBAL, true)]
#[tokio::test]
async fn private_id_matching_a_wildcard_requires_authorization(
    #[case] auth: &str,
    #[case] wildcard: &str,
    #[case] authorized: bool,
) {
    let private = PRIVATE.replace("id: private", "id: emb-private");
    let app = catalog_app(&format!("{wildcard}\n{private}"), "", auth);
    let request = r#"{"model":"emb-private","input":"hello"}"#;
    if authorized {
        assert_mock(app, request, "emb-private", &[2.0_f64]).await;
        return;
    }
    let answer = post(app, request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("emb-private"));
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, "400");
}

#[tokio::test]
async fn registered_embedding_name_precedes_a_matching_id() {
    let rows = "- {model_name: emb, model_info: {id: named}, litellm_params: {model: huggingface/org/named, mock_response: [1]}}
- {model_name: other, model_info: {id: emb}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let app = catalog_app(rows, "", RED);
    assert_mock(app, adapters::TEXT, "named", &[1.0_f64]).await;
}

#[rstest]
#[case::unknown("", StatusCode::BAD_REQUEST)]
#[case::admitted(GLOBAL, StatusCode::OK)]
#[tokio::test]
async fn missing_embedding_group_requires_proxy_admission(
    #[case] wildcard: &str,
    #[case] status: StatusCode,
) {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: spare, model_info: {{id: hub}}, litellm_params: {{model: huggingface/org/embed, api_base: http://{}, input_type: feature-extraction}}}}\n{wildcard}",
        upstream.address
    );
    let app = catalog_app(&rows, DEFAULT_SPARE, RED);
    let request = r#"{"model":"different","input":"hello"}"#;
    let answer = post(app, request, status).await;
    if wildcard.is_empty() {
        let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
        assert_eq!(reply.error.message, litellm_text("different"));
        assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert_eq!(upstream.finish().unwrap().line, "POST / HTTP/1.1");
    }
}

#[rstest]
#[case::ordinary("{}")]
#[case::viewer(r#"{"user_role":"proxy_admin_viewer"}"#)]
#[case::other_team(RED)]
#[tokio::test]
async fn team_public_names_are_scoped(#[case] auth: &str) {
    let app = catalog_app(PRIVATE, "", auth);
    let _answer = post(app, SERVED, StatusCode::BAD_REQUEST).await;
}

#[rstest]
#[case::active("")]
#[case::blocked(", blocked: true")]
#[case::reserved(&format!(", blocked: true, {RESERVED}"))]
#[tokio::test]
async fn another_team_cannot_select_an_embedding_id(#[case] info: &str) {
    let rows = PRIVATE.replace("id: private", &format!("id: private{info}"));
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "private");
    let answer = post(app, &request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("private"));
}

#[tokio::test]
async fn proxy_admin_resolves_only_unambiguous_team_public_names() {
    let unique = catalog_app(PRIVATE, "", ADMIN);
    assert_mock(unique, SERVED, "private", &[2.0_f64]).await;
    let other = PRIVATE
        .replace("blue", "red")
        .replace("internal", "other")
        .replace("[2]", "[3]")
        .replace("id: private", "id: other");
    let rows = format!("{PRIVATE}\n{other}");
    let state = installed(&rows, &rows);
    let routes = adapters::routes(state);
    let admin = routes
        .clone()
        .layer(Extension(caller_through_key_stage(ADMIN)));
    let answer = post(admin.clone(), SERVED, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, "400");
    assert!(
        reply
            .error
            .message
            .contains("matches deployments from multiple teams")
    );
    let request = SERVED.replace("served", "private");
    assert_mock(admin, &request, "private", &[2.0_f64]).await;
    let ordinary = routes.layer(Extension(caller_through_key_stage("{}")));
    let denied = post(ordinary, &request, StatusCode::BAD_REQUEST).await;
    let error: ErrorEnvelope = serde_json::from_slice(&denied).unwrap();
    assert_eq!(error.error.message, litellm_text("private"));
}

#[tokio::test]
async fn reserved_id_precedes_pause() {
    let info = format!("id: pinned, team_id: red, blocked: true, {RESERVED}");
    let spare = format!("id: spare, blocked: true, {RESERVED}");
    let mut state = adapters::paired([HUB; 2], [&info, &spare]);
    Arc::get_mut(&mut state.executor).unwrap().clock = || 43_200;
    let app = adapters::routes(Arc::new(state)).layer(Extension(caller_through_key_stage(RED)));
    let request = SERVED.replace("served", "pinned");
    let answer = post(app.clone(), &request, StatusCode::BAD_REQUEST).await;
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    let error = &envelope["error"];
    assert_eq!(
        error["message"],
        "Deployment huggingface/a/b is reserved for another team until 00:00 UTC"
    );
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "400");
    let _blocked = post(app, adapters::TEXT, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn reserved_id_admits_its_team() {
    let rows = PRIVATE.replace("id: private", &format!("id: private, {RESERVED}"));
    let app = catalog_app(&rows, "", r#"{"team_id":"blue"}"#);
    let request = SERVED.replace("served", "private");
    assert_mock(app, &request, "private", &[2.0_f64]).await;
}

#[tokio::test]
async fn blocked_embedding_id_returns_service_unavailable() {
    let pinned = "- {model_name: regular, model_info: {id: emb-pinned, blocked: true}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let app = catalog_app(pinned, "", RED);
    let status = StatusCode::SERVICE_UNAVAILABLE;
    let answer = post(app, r#"{"model":"emb-pinned","input":"hello"}"#, status).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.error_type, "internal_server_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, status.as_str());
}
