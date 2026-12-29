use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Extension, Router, http::StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{error::FixtureError, reply::reply, server::serve};
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::record::CooldownRecord;
use betterlite_router::cooldown_state::settings::Settings;
use betterlite_router::cooldown_state::shared::{CooldownWriteFuture, SharedCooldowns};
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::routing_read_batch::local::{LocalTier, ReadTierSettings, TierState};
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
#[case::middle("z130")]
#[case::penultimate("z199")]
#[tokio::test]
async fn short_cooldown_survives(#[case] id: &str) {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some(id)).await;
    fill(&writer, &ids, Some(id)).await;
    exhausted(&reader, "emb", "11", COOLING).await;
    exhausted(&reader, "emb", "11", COOLING).await;
}

#[tokio::test]
async fn evicted_named_cooldown() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some("z0")).await;
    fill(&writer, &ids, None).await;
    let message = exhausted(&reader, "emb", "5", LIMITED).await;
    assert!(!message.contains(r#""z0""#));
    assert!(message.contains(r#""a""#));
    exhausted(&reader, "emb", "5", LIMITED).await;
}

#[tokio::test]
async fn named_promotion_survives() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some("z0")).await;
    let runtime = reader.token_limits.as_ref().unwrap();
    cool(runtime, "z0", 11.0_f64).await;
    cool(runtime, "z1", 20.0_f64).await;
    fill(&writer, &ids[2..], None).await;
    exhausted(&reader, "emb", "11", COOLING).await;
    let expiry = runtime
        .cooldowns
        .cooldowns
        .local_expiries(&ids[..1])
        .unwrap();
    assert_eq!(expiry[0].unwrap().to_bits(), 14.0_f64.to_bits());
    exhausted(&reader, "emb", "11", COOLING).await;
}

#[rstest]
#[case::full(999, "5", LIMITED)]
#[case::overflow(1_000, "37", COOLING)]
#[tokio::test]
async fn oldest_reservation_is_released(
    #[case] count: u16,
    #[case] delay: &str,
    #[case] kind: &str,
) {
    let ids = large_ids(count);
    let (_redis, reader, writer) = large_pool(&ids, Some("z0")).await;
    fill(&writer, &ids, None).await;
    let message = exhausted(&reader, "emb", delay, kind).await;
    // Every reservation freed by this reread makes the following miss eligible.
    assert_eq!(message.contains(r#""z1""#), kind == COOLING);
    assert!(message.contains(r#""z800""#));
    assert!(message.contains(r#""a""#));
}

#[tokio::test]
async fn backfill_follows_catalog_order() {
    let mut ids = large_ids(200);
    ids.rotate_left(1);
    let rows = ids.iter().map(|id| private("emb", id)).collect::<Vec<_>>();
    let (_redis, reader, writer) = replicas(&rows.join("\n"), None).await;
    fill(&writer, &ids, Some("a")).await;
    exhausted(&reader, "emb", "11", LIMITED).await;
    let service = &reader.token_limits.as_ref().unwrap().cooldowns;
    let local = service.local_cooling_ids(&ids).unwrap();
    assert_eq!(local, ids.into_iter().skip(1).collect::<Vec<_>>());
}

async fn fill_long_cooldowns(runtime: &Runtime) {
    for index in 0..200_u16 {
        cool(runtime, &format!("z{index}"), 900.0_f64).await;
    }
}

#[tokio::test]
async fn evict_before_promotion() {
    let ids = large_ids(200);
    let (_redis, reader, writer) = large_pool(&ids, Some("a")).await;
    fill_long_cooldowns(reader.token_limits.as_ref().unwrap()).await;
    cool(&writer, "a", 37.0_f64).await;
    // The catalog reread restores the displaced local hit and still returns its snapshot of a.
    let message = exhausted(&reader, "emb", "37", COOLING).await;
    assert!(message.contains(r#""z0""#));
    assert!(message.contains(r#""a""#));
}

#[rstest]
#[case::disabled(0, [None, None])]
#[case::only_last(1, [None, Some(11)])]
#[case::both(2, [Some(37), Some(11)])]
fn cooldown_tier_capacity(#[case] max_entries: usize, #[case] kept: [Option<u32>; 2]) {
    let mut tier = LocalTier {
        settings: ReadTierSettings {
            backfill_ttl_seconds: 600.0_f64,
            read_expiry_seconds: 1.0_f64,
            max_entries,
            max_last_reads: max_entries,
        },
        clock: Arc::new(|| 3.0_f64),
        state: Mutex::new(TierState::default()),
    };
    let keys = ["z", "a"].map(|id| RouteKey::parse(&format!("deployment:{id}:cooldown")).unwrap());
    let pending = tier.prepare(&keys);
    assert_eq!(tier.state.lock().unwrap().last_reads.len(), max_entries);
    tier.release(&pending.reservation);
    assert!(tier.state.lock().unwrap().last_reads.is_empty());
    let fetched = BTreeMap::from([(keys[0].clone(), 37_u32), (keys[1].clone(), 11_u32)]);
    tier.backfill(&keys, &fetched);
    assert_eq!(tier.batch_get(&keys), kept);
    assert_eq!(tier.apply(&keys[1..], &[None], &fetched), [Some(11)]);
    assert_eq!(tier.batch_get(&keys), [None, kept[1]]);
    let merged = tier.apply(&keys, &[None, None], &fetched);
    assert_eq!(merged, [Some(37), Some(11)]);
    assert_eq!(tier.batch_get(&keys), kept);
    tier.clock = Arc::new(|| 603.0_f64);
    assert_eq!(tier.batch_get(&keys), kept);
    assert_eq!(tier.apply(&keys[1..], &[None], &fetched), [Some(11)]);
    tier.clock = Arc::new(|| 604.0_f64);
    assert_eq!(tier.batch_get(&keys), [None, kept[1]]);
    tier.settings.max_entries = 0;
    tier.backfill(&keys, &BTreeMap::new());
    assert_eq!(tier.batch_get(&keys), [None, None]);
}

#[test]
fn renewed_read_keeps_its_place() {
    let tier = LocalTier::<u32> {
        settings: ReadTierSettings {
            backfill_ttl_seconds: 600.0_f64,
            read_expiry_seconds: 0.0_f64,
            max_entries: 2,
            max_last_reads: 3,
        },
        clock: Arc::new(|| 3.0_f64),
        state: Mutex::new(TierState::default()),
    };
    let keys = ["z", "b", "a"].map(|id| RouteKey::parse(id).unwrap());
    let reserved = || {
        let state = tier.state.lock().unwrap();
        state.last_reads.keys().cloned().collect::<Vec<_>>()
    };
    let _first = tier.prepare(&keys[..2]);
    let _renewed = tier.prepare(&keys[..1]);
    assert_eq!(reserved(), keys[..2]);
    let _full = tier.prepare(&keys[2..]);
    assert_eq!(reserved(), keys);
    let pending = tier.prepare(&keys[1..2]);
    assert_eq!(reserved(), keys[1..]);
    let _refilled = tier.prepare(&keys[..1]);
    tier.release(&pending.reservation);
    assert_eq!(
        reserved(),
        [keys[2].clone(), keys[0].clone(), keys[1].clone()]
    );
}

struct DelayedRead {
    store: StoreCooldowns,
    pending: Notify,
    resume: Notify,
}

impl SharedCooldowns for DelayedRead {
    fn batch_read<'store>(
        &'store self,
        keys: &'store [RouteKey],
    ) -> BatchReadFuture<'store, CooldownRecord> {
        Box::pin(async move {
            let result = self.store.batch_read(keys).await;
            if keys
                .iter()
                .any(|key| key.as_ref() == "deployment:a:cooldown")
            {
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

fn delay_last_read(reader: &mut Arc<ServerState>, clock: &Arc<AtomicU32>) -> Arc<DelayedRead> {
    let state = Arc::get_mut(reader).unwrap();
    let runtime = state.token_limits.as_mut().unwrap();
    let delayed = Arc::new(DelayedRead {
        store: StoreCooldowns {
            store: runtime.io.remote.clone(),
        },
        pending: Notify::new(),
        resume: Notify::new(),
    });
    let service = Arc::get_mut(&mut runtime.cooldowns).unwrap();
    let settings = Settings {
        default_cooldown_time: 5.0_f64,
        redis_read_interval_seconds: 60.0_f64,
        enable_health_check_routing: false,
        staleness_threshold: 600.0_f64,
        ignore_transient_errors: false,
    };
    let now = Arc::clone(clock);
    let shared = Arc::clone(&delayed);
    service.cooldowns = CooldownCache::new(
        &settings,
        shared,
        Arc::new(move || f64::from(now.load(Ordering::SeqCst))),
    );
    delayed
}

#[tokio::test]
async fn expires_during_shared_read() {
    let ids = large_ids(200);
    let (_redis, mut reader, writer) = large_pool(&ids, Some("z0")).await;
    let clock = Arc::new(AtomicU32::new(0));
    let delayed = delay_last_read(&mut reader, &clock);
    cool(&writer, "z0", 3.0_f64).await;
    cool(&writer, "a", 37.0_f64).await;
    let reads = CooldownReads {
        service: Arc::clone(&reader.token_limits.as_ref().unwrap().cooldowns),
    };
    assert_eq!(reads.cooling(&ids[..1]).await, ["z0"]);
    let expire = async {
        delayed.pending.notified().await;
        clock.store(3, Ordering::SeqCst);
        delayed.resume.notify_one();
    };
    let response = exhausted(&reader, "emb", "5", LIMITED);
    let (message, ()) = timeout(Duration::from_secs(10), join(response, expire))
        .await
        .unwrap();
    assert!(message.contains(r#"cooldown_list=["a"]"#));
}

async fn concurrent_writes(
    runtime: &Runtime,
    delayed: &DelayedRead,
    ids: &[String],
    duration: f64,
    overwrite: bool,
) {
    delayed.pending.notified().await;
    cool(runtime, "a", duration).await;
    let cache = &runtime.cooldowns.cooldowns;
    let expiry = cache.local_expiries(ids).unwrap();
    let deadline = duration.mul_add(1.0_f64, 3.0_f64);
    assert_eq!(
        expiry.last().unwrap().unwrap().to_bits(),
        deadline.to_bits()
    );
    if overwrite {
        assert_eq!(expiry[0], None);
        cool(runtime, "z1", 41.0_f64).await;
        let updated = cache.local_expiries(ids).unwrap();
        assert_eq!(updated.last(), Some(&None));
        assert_eq!(updated[1].unwrap().to_bits(), 37.0_f64.to_bits());
        let records = cache.local_records(&ids[1..2]).unwrap();
        let seconds = records[0].as_ref().unwrap().cooldown_time;
        assert_eq!(seconds.to_bits(), 41.0_f64.to_bits());
    }
    delayed.resume.notify_one();
}

#[rstest]
#[case::shared_hit(199, 20.0_f64, false, Some(37.0_f64))]
#[case::shared_miss(200, 20.0_f64, false, Some(20.0_f64))]
#[case::short_write(200, 4.0_f64, false, Some(4.0_f64))]
#[case::overwrite(200, 4.0_f64, true, None)]
#[tokio::test]
async fn write_during_promotion(
    #[case] count: u16,
    #[case] duration: f64,
    #[case] overwrite: bool,
    #[case] expected: Option<f64>,
) {
    let ids = large_ids(count);
    let (promoted, pending) = ids.split_at(usize::from(count));
    let (_redis, mut reader, writer) = large_pool(&ids, Some("z0")).await;
    let clock = Arc::new(AtomicU32::new(3));
    let delayed = delay_last_read(&mut reader, &clock);
    // The last key has a shared value only when it follows 199 promoted records.
    fill(&writer, &ids[..200], Some("z0")).await;
    let runtime = reader.token_limits.as_ref().unwrap();
    let reads = CooldownReads {
        service: Arc::clone(&runtime.cooldowns),
    };
    assert_eq!(reads.cooling(promoted).await, promoted);
    let write = concurrent_writes(runtime, &delayed, &ids, duration, overwrite);
    let response = exhausted(&reader, "emb", "5", LIMITED);
    let (message, ()) = timeout(Duration::from_secs(10), join(response, write))
        .await
        .unwrap();
    assert!(!message.contains(r#""z0""#));
    assert_eq!(message.contains(r#""a""#), expected.is_some());
    let survivors = if overwrite { promoted } else { ids.as_slice() };
    let active = runtime.cooldowns.local_cooling_ids(&ids).unwrap();
    assert_eq!(active, survivors[1..]);
    let cache = &runtime.cooldowns.cooldowns;
    let expiry = cache.local_expiries(pending).unwrap();
    let deadline = duration.mul_add(1.0_f64, 3.0_f64).to_bits();
    assert_eq!(expiry[0].map(f64::to_bits), expected.map(|_| deadline));
    let records = cache.local_records(pending).unwrap();
    let seconds = records[0]
        .as_ref()
        .map(|record| record.cooldown_time.to_bits());
    assert_eq!(seconds, expected.map(f64::to_bits));
}

#[tokio::test]
async fn overwrite_evicted_key() {
    let ids = large_ids(199);
    let (_redis, reader, _writer) = large_pool(&ids, Some("z0")).await;
    let runtime = reader.token_limits.as_ref().unwrap();
    fill(runtime, &ids, Some("z0")).await;
    cool(runtime, "z0", 41.0_f64).await;
    let cache = &runtime.cooldowns.cooldowns;
    let expiry = cache.local_expiries(&ids[..2]).unwrap();
    assert_eq!(expiry[0].unwrap().to_bits(), 44.0_f64.to_bits());
    assert_eq!(expiry[1].unwrap().to_bits(), 40.0_f64.to_bits());
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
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
#[case::global(GLOBAL)]
#[case::team(&PRIVATE.replace("blue", "red").replace("served", "emb-*"))]
#[tokio::test]
async fn wildcard_matches_do_not_dispatch_embeddings(#[case] rows: &str) {
    let app = catalog_app(rows, "", RED);
    let request = r#"{"model":"emb-item","input":"hello"}"#;
    let answer = post(app, request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("emb-item"));
}

#[tokio::test]
async fn registered_team_pattern_name_uses_its_literal_deployment() {
    let rows = PRIVATE.replace("blue", "red").replace("served", "emb-*");
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "emb-*");
    assert_mock(app, &request, "private", &[2.0_f64]).await;
}

#[tokio::test]
async fn inferred_embedding_wildcard_does_not_dispatch_or_fall_back() {
    let rows = "- {model_name: 'bedrock/*', model_info: {id: titan}, litellm_params: {model: 'bedrock/amazon.titan-embed-text-v2:0', mock_response: [1]}}
- {model_name: spare, model_info: {id: spare}, litellm_params: {model: huggingface/org/embed, mock_response: [2]}}";
    let app = catalog_app(rows, DEFAULT_SPARE, RED);
    let request = r#"{"model":"amazon.titan-embed-text-v2:0","input":"hello"}"#;
    let _answer = post(app, request, StatusCode::BAD_REQUEST).await;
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
