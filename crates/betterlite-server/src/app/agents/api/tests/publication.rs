use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PublicGroupConfigWriter as _, PublicGroupStore,
};
use betterlite_server_mcp::proxy_config_state::database::ConfigSectionTransaction as _;
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use deadpool_postgres::Pool;
use futures_util::FutureExt as _;
use futures_util::future::join;
use rstest::rstest;
use tempfile::tempdir;
use tokio::fs;
use tokio::task::yield_now;
use tokio::time::timeout;

use super::{
    MASTER, OTHER_OWNED_LIST, OWNED_ONLY, POLICY_AGENT, PUBLIC_AGENT, Reload, call, config,
    database, gateway_state, names, point_config, reloading_state, router, write_error,
    writer_over,
};
use crate::app::agents::api::config_file::tests::held;
use crate::app::agents::api::config_file::{LOCK_WAIT, LockedConfig};
use crate::app::agents::api::group_writer::database::{CommitOrder, locked_row};
use crate::app::agents::api::group_writer::{
    GroupWriteError, Publication, SettingsGroupWriter, settle_groups,
};
use crate::app::agents::api::public_groups::PublicAgentGroups;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

// A blocked database statement or file lock must fail the test instead of hanging it.
const LIMIT: Duration = Duration::from_secs(10);
const CACHED: &str = "litellm_config:param:litellm_settings";

const LOCAL: CacheOptions = CacheOptions {
    ttl: None,
    local_only: true,
    refresh_ttl: false,
};

fn appending(agent_id: &str) -> GroupAppend {
    GroupAppend {
        agent_id: agent_id.to_owned(),
        known_ids: BTreeSet::from([agent_id.to_owned()]),
    }
}

#[tokio::test]
async fn two_single_agent_publications_at_once_keep_both_agents() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), EMPTY).await;
    let writer = writer_over(&state);
    let groups = PublicAgentGroups::default();
    let (first, second) = join(
        writer.append_public_group(appending("agent-1"), Arc::new(groups.clone())),
        writer.append_public_group(appending("agent-2"), Arc::new(groups.clone())),
    )
    .await;
    first.unwrap().unwrap();
    second.unwrap().unwrap();
    let mut listed = groups.groups().unwrap();
    listed.sort();
    assert_eq!(listed, names(&["agent-1", "agent-2"]));
    let live = state.shared.config_sync.live_config.lock().await.snapshot();
    let saved: Vec<String> =
        serde_json::from_value(live["litellm_settings"]["public_agent_groups"].clone()).unwrap();
    assert_eq!(saved.len(), 2);
    let again = writer
        .append_public_group(appending("agent-1"), Arc::new(groups))
        .await
        .unwrap();
    assert_eq!(again, None);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

fn litellm_row(values: &[(&str, JsonValue)]) -> SettingsStore {
    let mut store = SettingsStore::from(Section::LitellmSettings);
    let row: BTreeMap<String, JsonValue> = values
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    store.apply_db_row(DbRow::from(Section::LitellmSettings), row);
    store
}

// the MCP save sets its list in the live settings while the agent save waits on the database, and both lists survive
#[test]
fn an_mcp_settings_save_during_the_database_save_keeps_both_lists() {
    let previous = JsonValue::from(vec!["agent-0"]);
    let before = litellm_row(&[
        ("drop_params", JsonValue::Bool(true)),
        ("public_agent_groups", previous.clone()),
    ]);
    let saved = litellm_row(&[
        ("drop_params", JsonValue::Bool(true)),
        ("public_agent_groups", JsonValue::from(vec!["agent-1"])),
    ]);
    let mut live = before.clone();
    let docs = JsonValue::from(vec!["docs"]);
    let mut published = live.resolved();
    published.insert(String::from("public_mcp_servers"), docs.clone());
    live.apply_runtime_values(published);
    settle_groups(&mut live, &before, saved.clone());
    assert_eq!(live.get("drop_params"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        live.resolution("public_agent_groups"),
        Resolution::Db(&JsonValue::from(vec!["agent-1"]))
    );
    assert_eq!(
        live.get("public_agent_groups"),
        Some(&JsonValue::from(vec!["agent-1"]))
    );
    assert_eq!(live.get("public_mcp_servers"), Some(&docs));
    let restored = BTreeMap::from([
        (String::from("public_agent_groups"), previous.clone()),
        (String::from("drop_params"), JsonValue::Bool(true)),
    ]);
    live.apply_db_row(DbRow::LitellmSettings, restored);
    assert_eq!(live.get("public_agent_groups"), Some(&previous));
    assert_eq!(live.get("public_mcp_servers"), Some(&docs));
    let mut untouched = before.clone();
    settle_groups(&mut untouched, &before, saved.clone());
    assert_eq!(untouched, saved);
}

const STALE: Reload<'static> = Reload {
    stored: r#"{"litellm_settings":{"public_agent_groups":["old"]}}"#,
    ..EMPTY
};

const EMPTY: Reload<'static> = Reload {
    yaml: "{}",
    general: "{}",
    stored: "{}",
};

pub(super) async fn stored_settings(pool: &Pool) -> BTreeMap<String, JsonValue> {
    let client = pool.get().await.unwrap();
    let row = client
        .query_one(READ_CONFIG_SQL, &[&"litellm_settings"])
        .await
        .unwrap();
    let text: String = row.try_get(0).unwrap();
    decode_section_values(Section::LitellmSettings, &text).unwrap()
}

async fn persisted(pool: &Pool) -> Vec<String> {
    let settings = stored_settings(pool).await;
    serde_json::from_value(settings["public_agent_groups"].clone()).unwrap()
}

#[rstest]
#[case::absent("{}")]
#[case::existing(r#"{"litellm_settings":{"public_agent_groups":[],"drop_params":true}}"#)]
#[tokio::test]
async fn independent_writers_keep_both_agents_in_the_database_row(#[case] stored: &str) {
    let (fixture, pool) = database().await;
    let first = writer_over(&reloading_state(pool.clone(), Reload { stored, ..EMPTY }).await);
    let second = writer_over(&reloading_state(pool.clone(), Reload { stored, ..EMPTY }).await);
    let (one, two) = join(
        first.append_public_group(appending("agent-1"), Arc::new(PublicAgentGroups::default())),
        second.append_public_group(appending("agent-2"), Arc::new(PublicAgentGroups::default())),
    )
    .await;
    one.unwrap().unwrap();
    two.unwrap().unwrap();
    let mut saved = persisted(&pool).await;
    saved.sort();
    assert_eq!(saved, names(&["agent-1", "agent-2"]));
    let mut alias = appending("agent-3");
    alias.known_ids.insert(String::from("agent-2"));
    let running = PublicAgentGroups::default();
    let duplicate = first
        .append_public_group(alias, Arc::new(running.clone()))
        .await
        .unwrap();
    assert_eq!(duplicate, None);
    let row = persisted(&pool).await;
    assert_eq!(row.len(), 2);
    assert_eq!(running.groups(), Some(row));
    pool.close();
    fixture.close_async().await.unwrap();
}

// LiteLLM's save_config clears the cached litellm_settings row, and a refused duplicate saves nothing to clear
#[tokio::test]
async fn a_database_append_evicts_the_cached_settings_row_and_a_duplicate_does_not() {
    let (fixture, pool) = database().await;
    let listed = Reload {
        stored: r#"{"litellm_settings":{"public_agent_groups":["agent-1"]}}"#,
        ..EMPTY
    };
    let writer = writer_over(&reloading_state(pool.clone(), listed).await);
    let cache = &writer.shared.config_sync.config_cache;
    cache
        .async_set_cache(CACHED, &Json::Bool(true), LOCAL)
        .await;
    let running = Arc::new(PublicAgentGroups::default());
    let duplicate = writer
        .append_public_group(
            appending("agent-1"),
            Arc::<PublicAgentGroups>::clone(&running),
        )
        .await
        .unwrap();
    assert_eq!(duplicate, None);
    assert_eq!(
        cache.async_get_cache(CACHED, true).await,
        Some(Json::Bool(true))
    );
    let added = writer
        .append_public_group(appending("agent-2"), running)
        .await
        .unwrap();
    assert_eq!(added, Some(names(&["agent-1", "agent-2"])));
    assert_eq!(cache.async_get_cache(CACHED, true).await, None);
    pool.close();
    fixture.close_async().await.unwrap();
}

// a bulk save to the file keeps the list it was given running, never the one the reload found in the YAML
#[tokio::test]
async fn a_bulk_file_save_keeps_the_given_list_running() {
    let (fixture, pool) = database().await;
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, PUBLIC_AGENT).await.unwrap();
    let shadowed = Reload {
        stored: r#"{"litellm_settings":{"public_agent_groups":["agent-9"]}}"#,
        ..OWNED_ONLY
    };
    let state = reloading_state(pool.clone(), shadowed).await;
    point_config(&state, path.clone(), false).await;
    let groups = PublicAgentGroups::default();
    let replacement = names(&["agent-2"]);
    let saved = writer_over(&state)
        .save_public_groups(replacement, Arc::new(groups.clone()))
        .await
        .unwrap();
    assert_eq!(saved, names(&["agent-2"]));
    assert_eq!(groups.groups(), Some(saved));
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::duplicates(names(&["agent-2", "agent-2"]))]
#[case::clear(Vec::new())]
#[tokio::test]
async fn bulk_replaces_a_pending_append_in_memory_and_in_the_row(#[case] replacement: Vec<String>) {
    let (fixture, pool) = database().await;
    let stale = Reload {
        stored: r#"{"litellm_settings":{"public_agent_groups":[]}}"#,
        ..EMPTY
    };
    let state = reloading_state(pool.clone(), stale).await;
    let writer = writer_over(&state);
    let groups = PublicAgentGroups::default();
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    blocker
        .lock_section(Section::LitellmSettings)
        .await
        .unwrap();
    let mut first = writer.append_public_group(appending("agent-1"), Arc::new(groups.clone()));
    assert!(first.as_mut().now_or_never().is_none());
    timeout(LIMIT, wait_for_writer(&blocker)).await.unwrap();
    let mut bulk = writer.save_public_groups(replacement.clone(), Arc::new(groups.clone()));
    assert!(bulk.as_mut().now_or_never().is_none());
    blocker.commit().await.unwrap();
    drop(client);
    assert_eq!(first.await.unwrap(), Some(names(&["agent-1"])));
    assert_eq!(bulk.await.unwrap(), replacement);
    let saved = persisted(&pool).await;
    assert_eq!(saved, replacement);
    assert_eq!(groups.groups(), Some(saved));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_shadowed_database_key_refreshes_the_running_list_from_yaml() {
    let (fixture, pool) = database().await;
    let shadowed = Reload {
        stored: r#"{"litellm_settings":{"public_agent_groups":["agent-2"]}}"#,
        ..OWNED_ONLY
    };
    let state = reloading_state(pool.clone(), shadowed).await;
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let application = router(state, Router::new(), Router::new());
    let path = "/v1/agents/agent-1/make_public";
    let (status, refusal) = call(&application, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refusal["detail"],
        "Agent with name Agent One already in public agent groups"
    );
    let (_, listed) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed[0]["litellm_params"]["is_public"], true);
    assert_eq!(persisted(&pool).await, names(&["agent-2"]));
    drop(application);
    pool.close();
    fixture.close_async().await.unwrap();
}

// Even root cannot open a directory for writing. Supply the parsed document at the edit boundary.
#[tokio::test]
async fn duplicate_in_a_read_only_file_needs_no_write_access() {
    let folder = tempdir().unwrap();
    let target = folder.path().to_path_buf();
    let denied = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&target)
        .await
        .unwrap_err();
    assert_eq!(denied.kind(), ErrorKind::IsADirectory);
    let publication = Publication {
        append: Some(appending("agent-1")),
        groups: Vec::new(),
        running: Arc::new(PublicAgentGroups::default()),
    };
    let loaded = serde_saphyr::from_str(PUBLIC_AGENT).unwrap();
    let locked = LockedConfig::open(target, LOCK_WAIT).await.unwrap();
    let refused = locked
        .edit(move |path| publication.save_file(path, loaded))
        .await
        .unwrap_err();
    assert!(matches!(refused, GroupWriteError::Duplicate));
}

#[tokio::test]
async fn duplicate_in_the_file_is_a_bad_request() {
    let (fixture, pool) = database().await;
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, PUBLIC_AGENT).await.unwrap();
    let state = gateway_state("", Some(pool.clone()));
    point_config(&state, path.clone(), false).await;
    let application = router(state, Router::new(), Router::new());
    let route = "/v1/agents/agent-1/make_public";
    let (status, refused) = call(&application, Method::POST, route, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refused["detail"],
        "Agent with name Agent One already in public agent groups"
    );
    assert_eq!(fs::read_to_string(path).await.unwrap(), PUBLIC_AGENT);
    drop(application);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn cancelled_bulk_waiting_for_an_append_never_replaces_the_list() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, PUBLIC_AGENT).await.unwrap();
    let state = gateway_state("", None);
    point_config(&state, path.clone(), false).await;
    let writer = writer_over(&state);
    let groups = PublicAgentGroups::default();
    let holder = held(&path).await;
    let mut saving = writer.append_public_group(appending("agent-2"), Arc::new(groups.clone()));
    assert!(saving.as_mut().now_or_never().is_none());
    let replacement = names(&["agent-3"]);
    let bulk = writer.save_public_groups(replacement, Arc::new(groups.clone()));
    assert!(bulk.now_or_never().is_none());
    assert_eq!(groups.groups(), None);
    holder.release().await;
    let saved = timeout(LIMIT, saving).await.unwrap().unwrap().unwrap();
    assert_eq!(saved, names(&["agent-1", "agent-2"]));
    assert_eq!(groups.groups(), Some(saved));
    let following = writer.append_public_group(appending("agent-3"), Arc::new(groups));
    let next = timeout(LIMIT, following).await.unwrap().unwrap();
    assert_eq!(next, Some(names(&["agent-1", "agent-2", "agent-3"])));
}

async fn wait_for_writer(blocker: &DbSession<'_>) {
    let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks
        WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
    while !blocker
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, bool>(0)
    {
        yield_now().await;
    }
}

#[tokio::test]
async fn disconnect_during_persistence_finishes_the_append_and_cache_eviction() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), STALE).await;
    let writer = writer_over(&state);
    let running = PublicAgentGroups::default();
    let cache = &state.shared.config_sync.config_cache;
    cache
        .async_set_cache(CACHED, &Json::Bool(true), LOCAL)
        .await;
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    blocker
        .query_one(
            &format!("{READ_CONFIG_SQL} FOR UPDATE"),
            &[&"litellm_settings"],
        )
        .await
        .unwrap();
    let mut reply = writer.append_public_group(appending("agent-1"), Arc::new(running.clone()));
    assert!(reply.as_mut().now_or_never().is_none());
    timeout(LIMIT, wait_for_writer(&blocker)).await.unwrap();
    assert_eq!(running.groups(), Some(names(&["old"])));
    drop(reply);
    yield_now().await;
    blocker.commit().await.unwrap();
    drop(client);
    let tracker = &state.shared.http.tracker;
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(LIMIT, tracker.wait()).await.unwrap();
    assert_eq!(persisted(&pool).await, names(&["old", "agent-1"]));
    assert_eq!(running.groups(), Some(names(&["old", "agent-1"])));
    assert_eq!(cache.async_get_cache(CACHED, true).await, None);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_failed_overlay_reload_never_replaces_the_running_groups() {
    let (fixture, pool) = database().await;
    let invalid = Reload {
        stored: r#"{"litellm_settings":[]}"#,
        ..EMPTY
    };
    let state = reloading_state(pool.clone(), invalid).await;
    let running = PublicAgentGroups::default();
    running.set_groups(names(&["old"]));
    let refused = writer_over(&state)
        .save_public_groups(Vec::new(), Arc::new(running.clone()))
        .await
        .unwrap_err();
    assert!(matches!(write_error(&refused), GroupWriteError::Reload(_)));
    assert_eq!(running.groups(), Some(names(&["old"])));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_failed_bulk_reload_leaves_the_previous_list_visible() {
    let (fixture, pool) = database().await;
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, "include: [missing.yaml]").await.unwrap();
    let state = gateway_state(PUBLIC_AGENT, Some(pool.clone()));
    point_config(&state, path, false).await;
    let app = router(state, Router::new(), Router::new());
    let body = Some(r#"{"agent_ids":[]}"#);
    let (status, _) = call(&app, Method::POST, "/v1/agents/make_public", body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let (_, listed) = call(&app, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed[0]["litellm_params"]["is_public"], true);
    drop(app);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn identical_bulk_after_stale_reload_keeps_the_overlapping_mcp_row() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), STALE).await;
    let writer = writer_over(&state);
    let mut client = pool.get().await.unwrap();
    let mcp = client.transaction().await.unwrap();
    mcp.lock_section(Section::LitellmSettings).await.unwrap();
    let running = PublicAgentGroups::default();
    let list = names(&["agent-1"]);
    let mut bulk = writer.save_public_groups(list.clone(), Arc::new(running.clone()));
    assert!(bulk.as_mut().now_or_never().is_none());
    timeout(LIMIT, wait_for_writer(&mcp)).await.unwrap();
    assert_eq!(running.groups(), Some(list.clone()));
    let row = litellm_row(&[
        ("public_agent_groups", JsonValue::from(list.clone())),
        ("public_mcp_servers", JsonValue::from(vec!["docs"])),
    ]);
    mcp.write_values(Section::LitellmSettings, &row.resolved())
        .await
        .unwrap();
    let live = &state.shared.config_sync.live_config;
    live.lock().await.litellm_settings = row;
    mcp.commit().await.unwrap();
    drop(client);
    assert_eq!(bulk.await.unwrap(), list);
    let settings = live.lock().await.litellm_settings.clone();
    assert_eq!(
        settings.resolution("public_agent_groups"),
        Resolution::Db(&JsonValue::from(list.clone()))
    );
    assert_eq!(
        settings.get("public_mcp_servers"),
        Some(&JsonValue::from(vec!["docs"]))
    );
    assert_eq!(running.groups(), Some(list));
    pool.close();
    fixture.close_async().await.unwrap();
}

#[test]
fn a_delayed_commit_cannot_undo_a_later_publication() {
    let order = CommitOrder::default();
    let mut live = ProxyConfigState::new(PathBuf::new(), true);
    let before = live.litellm_settings.clone();
    let running = PublicAgentGroups::default();
    let publication = |id: &str| Publication {
        append: None,
        groups: names(&[id]),
        running: Arc::new(running.clone()),
    };
    let commit = |state: &mut ProxyConfigState, revision: u64, id: &str| {
        let row = litellm_row(&[("public_agent_groups", JsonValue::from(vec![id]))]);
        let saved = publication(id);
        order.install(revision, state, &saved, (&before, row));
        order.show(revision, &saved, &saved.groups);
    };
    commit(&mut live, 2, "second");
    commit(&mut live, 1, "first");
    assert_eq!(running.groups(), Some(names(&["second"])));
    assert_eq!(
        live.snapshot["litellm_settings"]["public_agent_groups"][0],
        "second"
    );
    let failed = publication("failed");
    order.show(4, &failed, &failed.groups);
    commit(&mut live, 3, "third");
    assert_eq!(running.groups(), Some(names(&["failed"])));
    assert_eq!(
        live.snapshot["litellm_settings"]["public_agent_groups"][0],
        "third"
    );
}

// Separate checkout limits let the settings saver use the same database while publication waits.
pub(super) async fn split_pools(settings: Pool, writes: Pool) -> Arc<ServerState> {
    let loaded = config(MASTER, &[]);
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore {
        pool: Some(settings),
    }));
    let (executor, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), Some(stores));
    shared.db = Some(Arc::new(PostgresStore { pool: Some(writes) }));
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    point_config(&state, PathBuf::from("proxy.yaml"), true).await;
    state
}

pub(super) async fn wait_for_pool(pool: &Pool) {
    timeout(LIMIT, async {
        while pool.status().waiting == 0 {
            yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn get_sees_a_bulk_replacement_before_the_database_save() {
    let (fixture, pool) = database().await;
    pool.resize(3);
    let state = reloading_state(pool.clone(), EMPTY).await;
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let app = router(state, Router::new(), Router::new());
    let path = "/v1/agents/make_public";
    let body = Some(r#"{"agent_ids":["agent-1"]}"#);
    assert_eq!(call(&app, Method::POST, path, body).await.0, StatusCode::OK);
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    blocker
        .lock_section(Section::LitellmSettings)
        .await
        .unwrap();
    let clear = call(&app, Method::POST, path, Some(r#"{"agent_ids":[]}"#));
    let during = async {
        wait_for_writer(&blocker).await;
        let (status, listed) = call(&app, Method::GET, "/v1/agents", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed[0]["litellm_params"]["is_public"], false);
        assert_eq!(persisted(&pool).await, names(&["agent-1"]));
        blocker.commit().await.unwrap();
    };
    let ((status, _body), ()) = timeout(LIMIT, join(clear, during)).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(persisted(&pool).await.is_empty());
    drop(app);
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn rejected_bulk(state: Arc<ServerState>) -> Router {
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let app = router(state, Router::new(), Router::new());
    let body = Some(r#"{"agent_ids":["agent-1"]}"#);
    let (bulk, _) = call(&app, Method::POST, "/v1/agents/make_public", body).await;
    assert_eq!(bulk, StatusCode::BAD_REQUEST);
    let (_, replaced) = call(&app, Method::GET, "/v1/agents", None).await;
    assert_eq!(replaced[0]["litellm_params"]["is_public"], true);
    app
}

#[derive(Clone, Copy, Debug)]
enum Contention {
    None,
    Section,
    Pool,
}

const NULL_GROUPS: &str = r#"{"litellm_settings":{"public_agent_groups":null}}"#;

#[rstest]
#[case::config_owned(Contention::None, STALE.stored)]
#[case::lock_timeout(Contention::Section, STALE.stored)]
#[case::null_lock_timeout(Contention::Section, NULL_GROUPS)]
#[case::pool_exhausted_after_reload(Contention::Pool, STALE.stored)]
#[case::null_pool_exhausted_after_reload(Contention::Pool, NULL_GROUPS)]
#[tokio::test]
async fn a_refused_append_refreshes_yaml_after_a_refused_bulk_save(
    #[case] contention: Contention,
    #[case] stored: &str,
) {
    let (fixture, pool) = database().await;
    let shadowed = Reload {
        yaml: OTHER_OWNED_LIST,
        stored,
        ..EMPTY
    };
    let state = reloading_state(pool.clone(), shadowed).await;
    let original = stored_settings(&pool).await;
    let app = rejected_bulk(state).await;
    refuse_append(&app, &pool, contention).await;
    let (status, refreshed) = call(&app, Method::GET, "/v1/agents", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refreshed[0]["litellm_params"]["is_public"], false);
    assert_eq!(stored_settings(&pool).await, original);
    drop(app);
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn refuse_append(app: &Router, pool: &Pool, contention: Contention) {
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    // The overlay fixture already holds the row, so only a checkout after reload can block.
    let held = match contention {
        Contention::Pool => Some(pool.get().await.unwrap()),
        Contention::Section => {
            blocker
                .lock_section(Section::LitellmSettings)
                .await
                .unwrap();
            None
        }
        Contention::None => None,
    };
    let path = "/v1/agents/agent-1/make_public";
    let append = call(app, Method::POST, path, None);
    let (single, refused) = timeout(LIMIT, append).await.unwrap();
    if matches!(contention, Contention::None) {
        assert_eq!(single, StatusCode::BAD_REQUEST);
        assert_eq!(refused["detail"]["keys"][0], "public_agent_groups");
    } else {
        assert_eq!(single, StatusCode::INTERNAL_SERVER_ERROR);
    }
    drop(held);
    blocker.rollback().await.unwrap();
}

#[derive(Default)]
struct RecordedGroups(Mutex<Vec<Vec<String>>>);

impl PublicGroupStore for RecordedGroups {
    fn groups(&self) -> Option<Vec<String>> {
        self.0.lock().unwrap().last().cloned()
    }

    fn set_groups(&self, groups: Vec<String>) {
        self.0.lock().unwrap().push(groups);
    }
}

#[rstest]
#[case::replace("agent-1")]
#[case::unchanged("old")]
#[tokio::test]
async fn bulk_publishes_once_per_save(#[case] agent: &str) {
    let (fixture, pool) = database().await;
    let writer = writer_over(&reloading_state(pool.clone(), STALE).await);
    let running = Arc::new(RecordedGroups::default());
    let saved = writer
        .save_public_groups(names(&[agent]), Arc::<RecordedGroups>::clone(&running))
        .await
        .unwrap();
    assert_eq!(saved, names(&[agent]));
    let recorded = running.0.lock().unwrap().clone();
    assert_eq!(recorded, [saved]);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn identical_bulk_keeps_the_row_version_and_cached_settings() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), STALE).await;
    let writer = writer_over(&state);
    let cache = &state.shared.config_sync.config_cache;
    cache
        .async_set_cache(CACHED, &Json::Bool(true), LOCAL)
        .await;
    let client = pool.get().await.unwrap();
    let version =
        r#"SELECT xmin::text FROM "LiteLLM_Config" WHERE param_name = 'litellm_settings'"#;
    let before: String = client.query_one(version, &[]).await.unwrap().get(0);
    let running = PublicAgentGroups::default();
    let list = names(&["old"]);
    let saved = writer
        .save_public_groups(list.clone(), Arc::new(running.clone()))
        .await
        .unwrap();
    assert_eq!(saved, list);
    let after: String = client.query_one(version, &[]).await.unwrap().get(0);
    assert_eq!(before, after);
    assert_eq!(
        cache.async_get_cache(CACHED, true).await,
        Some(Json::Bool(true))
    );
    assert_eq!(running.groups(), Some(list));
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn cancelled_waiters_release_capacity_without_starting_persistence() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), EMPTY).await;
    let writer = SettingsGroupWriter {
        shared: Arc::clone(&state.shared),
        order: Arc::new(CommitOrder::with_queue_limit(1)),
    };
    let running = PublicAgentGroups::default();
    let live = state.shared.config_sync.live_config.lock().await;
    let active = state.shared.http.tracker.len();
    let submit = || writer.save_public_groups(Vec::new(), Arc::new(running.clone()));
    let mut loading = submit();
    assert!(loading.as_mut().now_or_never().is_none());
    let mut queued = submit();
    assert!(queued.as_mut().now_or_never().is_none());
    let busy = submit().now_or_never().unwrap().unwrap_err();
    assert!(matches!(write_error(&busy), GroupWriteError::Busy(_)));
    drop(queued);
    assert!(submit().now_or_never().is_none());
    drop(loading);
    assert_eq!(state.shared.http.tracker.len(), active);
    drop(live);
    assert_eq!(running.groups(), None);
    assert!(submit().await.unwrap().is_empty());
    pool.close();
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::section(true)]
#[case::row(false)]
#[tokio::test]
async fn blocked_database_publication_fails_within_the_lock_deadline(#[case] section: bool) {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), STALE).await;
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    if section {
        blocker
            .lock_section(Section::LitellmSettings)
            .await
            .unwrap();
    } else {
        blocker
            .query_one(
                &format!("{READ_CONFIG_SQL} FOR UPDATE"),
                &[&"litellm_settings"],
            )
            .await
            .unwrap();
    }
    let writer = writer_over(&state);
    let running = PublicAgentGroups::default();
    let save = writer.save_public_groups(Vec::new(), Arc::new(running.clone()));
    let error = timeout(LIMIT, save).await.unwrap().unwrap_err();
    assert!(matches!(
        error.source.downcast_ref::<ConfigStateError>(),
        Some(ConfigStateError::Database { .. })
    ));
    assert_eq!(running.groups(), Some(Vec::new()));
    blocker.rollback().await.unwrap();
    drop(client);
    assert_eq!(persisted(&pool).await, names(&["old"]));
    pool.close();
    fixture.close_async().await.unwrap();
}

// PostgreSQL answers this COMMIT with an error, so the write certainly rolled back.
const REFUSE_COMMIT: &str = r#"
    CREATE FUNCTION refuse_commit() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        RAISE EXCEPTION 'refused at commit';
    END $$;
    CREATE CONSTRAINT TRIGGER refuse_at_commit AFTER INSERT OR UPDATE ON "LiteLLM_Config"
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse_commit();"#;

#[tokio::test]
async fn a_commit_the_database_refuses_keeps_the_cached_settings() {
    let (fixture, pool) = database().await;
    let writer = writer_over(&reloading_state(pool.clone(), STALE).await);
    let cache = &writer.shared.config_sync.config_cache;
    cache
        .async_set_cache(CACHED, &Json::Bool(true), LOCAL)
        .await;
    let client = pool.get().await.unwrap();
    client.batch_execute(REFUSE_COMMIT).await.unwrap();
    drop(client);
    let running = PublicAgentGroups::default();
    let save = writer.append_public_group(appending("agent-1"), Arc::new(running));
    let error = timeout(LIMIT, save).await.unwrap().unwrap_err();
    let refused = error.source.downcast_ref::<ConfigStateError>();
    assert!(matches!(refused, Some(ConfigStateError::Database { .. })));
    assert_eq!(
        cache.async_get_cache(CACHED, true).await,
        Some(Json::Bool(true))
    );
    assert_eq!(persisted(&pool).await, names(&["old"]));
    pool.close();
    fixture.close_async().await.unwrap();
}

// Hold COMMIT past the client deadline without PostgreSQL ending the statement first.
const STALL_COMMIT: &str = r#"
    CREATE FUNCTION stall_commit() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_WHEN = 'BEFORE' THEN
            SET LOCAL statement_timeout = 0;
            SET LOCAL lock_timeout = 0;
        ELSE
            PERFORM pg_advisory_xact_lock(42);
        END IF;
        RETURN NEW;
    END $$;
    CREATE TRIGGER clear_limits BEFORE UPDATE ON "LiteLLM_Config"
        FOR EACH ROW EXECUTE FUNCTION stall_commit();
    CREATE CONSTRAINT TRIGGER wait_at_commit AFTER UPDATE ON "LiteLLM_Config"
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION stall_commit();"#;

#[rstest]
#[case::begin(false)]
#[case::commit(true)]
#[tokio::test]
async fn stalled_connection_releases_the_publication_turn(#[case] committing: bool) {
    let (fixture, pool) = database().await;
    let writer = writer_over(&reloading_state(pool.clone(), STALE).await);
    let cache = &writer.shared.config_sync.config_cache;
    cache
        .async_set_cache(CACHED, &Json::Bool(true), LOCAL)
        .await;
    let mut client = pool.get().await.unwrap();
    let blocker = client.transaction().await.unwrap();
    let lock = "SELECT pg_advisory_xact_lock(42)";
    blocker.batch_execute(lock).await.unwrap();
    let connection = pool.get().await.unwrap();
    if committing {
        connection.batch_execute(STALL_COMMIT).await.unwrap();
    } else {
        // The outstanding query prevents the next checkout from receiving a BEGIN response.
        assert!(connection.batch_execute(lock).now_or_never().is_none());
    }
    drop(connection);
    let running = PublicAgentGroups::default();
    let save = writer.append_public_group(appending("agent-1"), Arc::new(running.clone()));
    let error = timeout(LIMIT, save).await.unwrap().unwrap_err();
    assert!(matches!(
        write_error(&error),
        GroupWriteError::PoolTimeout(_)
    ));
    assert_eq!(pool.status().size, 1);
    assert_eq!(running.groups(), Some(names(&["old"])));
    assert_eq!(
        cache.async_get_cache(CACHED, true).await.is_none(),
        committing
    );
    blocker.rollback().await.unwrap();
    drop(client);
    let next = writer.save_public_groups(Vec::new(), Arc::new(running));
    assert!(timeout(LIMIT, next).await.unwrap().unwrap().is_empty());
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn exhausted_pool_times_out_before_the_caller_deadline() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), EMPTY).await;
    let writer = writer_over(&state);
    let held = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let save = writer.save_public_groups(Vec::new(), Arc::new(PublicAgentGroups::default()));
    let error = timeout(LIMIT, save).await.unwrap().unwrap_err();
    assert!(matches!(
        write_error(&error),
        GroupWriteError::PoolTimeout(_)
    ));
    drop(held);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn transaction_limits_preserve_shorter_timeouts_and_reset_on_commit() {
    let (fixture, pool) = database().await;
    let mut client = pool.get().await.unwrap();
    client
        .batch_execute("SET lock_timeout = '800ms'; SET statement_timeout = '12s'")
        .await
        .unwrap();
    let transaction = client.transaction().await.unwrap();
    locked_row(&transaction).await.unwrap();
    let limits = "SELECT current_setting('lock_timeout'), current_setting('statement_timeout')";
    let local = transaction.query_one(limits, &[]).await.unwrap();
    assert_eq!(local.get::<_, String>(0), "800ms");
    assert_eq!(local.get::<_, String>(1), "5s");
    transaction.commit().await.unwrap();
    let restored = client.query_one(limits, &[]).await.unwrap();
    assert_eq!(restored.get::<_, String>(0), "800ms");
    assert_eq!(restored.get::<_, String>(1), "12s");
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}
