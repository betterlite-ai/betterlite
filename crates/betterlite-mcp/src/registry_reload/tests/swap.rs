#[tokio::test]
async fn swap_replaces_db_servers_wholesale() {
    let fixture = test_fixture();
    fixture
        .put_db_server(server(
            r#"{"server_id":"srv-old","name":"old","transport":"http"}"#,
        ))
        .await;
    fixture.rows.set(vec![row(PLAIN_ROW)]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert_eq!(fixture.db_ids().await, strings(&["srv-1"]));
    assert!(fixture.db_server("srv-old").await.is_none());
    assert_eq!(fixture.caches.invalidated(), strings(&["srv-1", "srv-old"]));
}

#[tokio::test]
async fn swap_invalidates_only_changed_ids() {
    let fixture = test_fixture();
    fixture
        .put_db_server(server(
            r#"{"server_id":"srv-a","name":"old-a","transport":"http","url":"https://mcp.test","updated_at":"2024-01-01T00:00:00Z"}"#,
        ))
        .await;
    fixture
        .put_db_server(server(
            r#"{"server_id":"srv-b","name":"old-b","transport":"http","url":"https://mcp.test","updated_at":"2024-01-01T00:00:00Z"}"#,
        ))
        .await;
    fixture.rows.set(vec![
        row(
            r#"{"server_id":"srv-a","transport":"http","url":"https://mcp.test","alias":"fresh-a","updated_at":"2024-01-01T00:00:00Z"}"#,
        ),
        row(
            r#"{"server_id":"srv-b","transport":"http","url":"https://mcp.test","alias":"fresh-b","updated_at":"2024-01-02T00:00:00Z"}"#,
        ),
    ]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    let held_a = fixture.db_server("srv-a").await.unwrap();
    let held_b = fixture.db_server("srv-b").await.unwrap();
    assert_eq!(held_a.fields.name, "old-a");
    assert_eq!(held_b.fields.name, "fresh-b");
    assert_eq!(fixture.caches.invalidated(), strings(&["srv-b"]));
}

#[tokio::test]
async fn swap_drops_discovery_state_for_missing_ids() {
    let fixture = test_fixture();
    fixture
        .put_db_server(server(
            r#"{"server_id":"srv-gone","name":"gone","transport":"http","url":"https://mcp.test","auth_type":"oauth2"}"#,
        ))
        .await;
    fixture.discovery.set_deferred("srv-gone", true);
    fixture.rows.set(Vec::new());
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(fixture.db_ids().await.is_empty());
    assert!(!fixture.discovery.slot_exists("srv-gone"));
    assert_eq!(fixture.caches.invalidated(), strings(&["srv-gone"]));
}

#[tokio::test]
async fn swap_reconciles_discovery_slots_for_new_records() {
    let fixture = test_fixture();
    fixture.rows.set(vec![
        row(OAUTH_ROW),
        row(r#"{"server_id":"srv-2","transport":"http","url":"https://mcp.test"}"#),
    ]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(fixture.discovery.slot_exists("srv-1"));
    assert!(!fixture.discovery.slot_exists("srv-2"));
}

#[tokio::test]
async fn swap_primes_discovery_for_staged_servers() {
    let fixture = test_fixture();
    fixture.rows.set(vec![row(OAUTH_ROW)]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    sleep(Duration::from_millis(500)).await;
    let calls = fixture.fetcher.calls();
    assert_eq!(calls.first().map(String::as_str), Some("https://mcp.test"));
}

#[tokio::test]
async fn swap_registers_openapi_tools_without_rebuilding_sink_mapping() {
    let fixture = test_fixture();
    let spec = corpus("petstore.json");
    let source = format!(
        r#"{{"server_id":"srv-1","transport":"http","url":"https://api.test","spec_path":"{spec}","server_name":"test_server"}}"#
    );
    fixture.rows.set(vec![row(&source)]);
    fixture
        .lister
        .plan("srv-1", ToolPlan::Tools(strings(&["test_server-listpets"])));
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(fixture.tools.tools().contains("test_server-listpets"));
    assert_eq!(fixture.tools.rebuilds(), 0);
    assert_eq!(
        fixture
            .tools
            .owners()
            .get("test_server-listpets")
            .map(String::as_str),
        Some("test_server")
    );
    fixture.settle().await;
    assert_eq!(fixture.lister.calls(), strings(&["srv-1"]));
    let owners = fixture.owners.read().unwrap().mapping.clone();
    assert_eq!(
        owners.get("listpets").map(String::as_str),
        Some("test_server")
    );
    assert_eq!(
        owners.get("test_server-listpets").map(String::as_str),
        Some("test_server")
    );
}

#[tokio::test]
async fn swap_skips_registration_for_empty_spec_path() {
    let fixture = test_fixture();
    fixture.rows.set(vec![row(
        r#"{"server_id":"srv-1","transport":"http","url":"https://api.test","spec_path":""}"#,
    )]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(fixture.tools.tools().is_empty());
    assert_eq!(fixture.tools.rebuilds(), 0);
    fixture.settle().await;
    assert!(fixture.lister.calls().is_empty());
}

#[tokio::test]
async fn swap_skips_initialization_without_openapi_tools() {
    let fixture = test_fixture();
    fixture.rows.set(vec![row(PLAIN_ROW)]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    fixture.settle().await;
    assert!(fixture.lister.calls().is_empty());
    assert!(fixture.tools.tools().is_empty());
}

#[tokio::test]
async fn swap_warns_on_shared_identifier_prefixes() {
    let fixture = test_fixture();
    fixture.rows.set(vec![
        row(
            r#"{"server_id":"srv-1","transport":"http","url":"https://mcp.test","alias":"shared"}"#,
        ),
        row(
            r#"{"server_id":"srv-2","transport":"http","url":"https://mcp.test","alias":"shared"}"#,
        ),
    ]);
    let (captured, _guard) = capture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(captured.text().contains("share the identifier 'shared'"));
}

#[tokio::test]
async fn swap_hydrates_config_servers() {
    let mut fixture = test_fixture();
    fixture.hydrator = FakeHydrator::returning(true);
    fixture
        .put_config_server(server(
            r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#,
        ))
        .await;
    fixture.rows.set(Vec::new());
    let (captured, _guard) = capture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    let held = fixture
        .registry
        .read()
        .await
        .config_servers
        .get("srv-cfg")
        .cloned()
        .unwrap();
    assert_eq!(held.fields.client_id.as_deref(), Some("hydrated"));
    assert_eq!(fixture.hydrator.calls(), strings(&["srv-cfg"]));
    assert!(
        captured
            .text()
            .contains("hydrated persisted DCR client onto config MCP server server_id=srv-cfg")
    );
}

#[tokio::test]
async fn swap_skips_hydration_when_dcr_returns_false() {
    let fixture = test_fixture();
    fixture
        .put_config_server(server(
            r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#,
        ))
        .await;
    fixture.rows.set(Vec::new());
    let (captured, _guard) = capture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    let held = fixture
        .registry
        .read()
        .await
        .config_servers
        .get("srv-cfg")
        .cloned()
        .unwrap();
    assert_eq!(held.fields.client_id, None);
    assert_eq!(fixture.hydrator.calls(), strings(&["srv-cfg"]));
    assert!(!captured.text().contains("hydrated persisted DCR client"));
}

#[tokio::test]
async fn swap_skips_write_back_when_config_server_disappears() {
    let mut fixture = test_fixture();
    let registry = Arc::clone(&fixture.registry);
    fixture.hydrator = FakeHydrator::returning(true).editing(&registry, |held, id| {
        held.config_servers.shift_remove(id);
    });
    fixture
        .put_config_server(server(
            r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#,
        ))
        .await;
    fixture.rows.set(Vec::new());
    let (captured, _guard) = capture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.reload().await.unwrap();
    assert!(
        fixture
            .registry
            .read()
            .await
            .config_servers
            .get("srv-cfg")
            .is_none()
    );
    assert_eq!(fixture.hydrator.calls(), strings(&["srv-cfg"]));
    assert!(!captured.text().contains("hydrated persisted DCR client"));
}

#[rstest]
#[case::kept(false, Some("hydrated"))]
#[case::renewed(true, None)]
#[tokio::test]
async fn swap_hydration_follows_generation(#[case] renew: bool, #[case] client_id: Option<&str>) {
    let mut fixture = test_fixture();
    let installed = server(r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#);
    let started = Arc::new(ConfigOrigin::from_fields(&installed.fields, None));
    let generations = Arc::clone(&fixture.tools.generations);
    generations
        .lock()
        .unwrap()
        .insert(String::from("srv-cfg"), Arc::clone(&started));
    let hydrator = FakeHydrator::returning(true);
    fixture.hydrator = if renew {
        hydrator.renewing(&generations)
    } else {
        hydrator
    };
    fixture.put_config_server(installed).await;
    fixture.rows.set(Vec::new());
    let builder = fixture.builder();
    fixture.mutator(&builder).reload().await.unwrap();
    let held = fixture.registry.read().await.config_servers["srv-cfg"].clone();
    assert_eq!(held.fields.client_id.as_deref(), client_id);
    let current = fixture.tools.config_generation("srv-cfg").unwrap();
    assert_eq!(Arc::ptr_eq(&current, &started), !renew);
}

#[rstest]
#[case::unrelated(
    |held: &mut ServerRegistry, id: &str| held.config_servers[id].fields.instructions = Some("kept".to_owned()),
    Some("hydrated"),
    |fields: &ServerFields| fields.instructions.as_deref() == Some("kept")
)]
#[case::explicit(
    |held: &mut ServerRegistry, id: &str| held.config_servers[id].fields.client_id = Some("explicit".to_owned()),
    Some("explicit"),
    |fields: &ServerFields| fields.url.is_none()
)]
#[case::blank(
    |held: &mut ServerRegistry, id: &str| held.config_servers[id].fields.client_id = Some(String::new()),
    Some("hydrated"),
    |fields: &ServerFields| fields.url.is_none()
)]
#[tokio::test]
async fn swap_hydration_merges_live_entry(
    #[case] edit: fn(&mut ServerRegistry, &str),
    #[case] client_id: Option<&str>,
    #[case] survived: fn(&ServerFields) -> bool,
) {
    let mut fixture = test_fixture();
    let registry = Arc::clone(&fixture.registry);
    fixture.hydrator = FakeHydrator::returning(true).editing(&registry, edit);
    fixture
        .put_config_server(server(
            r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#,
        ))
        .await;
    fixture.rows.set(Vec::new());
    let builder = fixture.builder();
    fixture.mutator(&builder).reload().await.unwrap();
    let held = registry.read().await.config_servers["srv-cfg"].clone();
    assert_eq!(held.fields.client_id.as_deref(), client_id);
    assert!(survived(&held.fields));
}

#[tokio::test]
async fn live_hydration_keeps_caller_clone() {
    let fixture = test_fixture();
    fixture
        .put_config_server(server(
            r#"{"server_id":"srv-cfg","name":"cfg","transport":"http"}"#,
        ))
        .await;
    let hydrator = FakeHydrator::returning(true);
    let live = LiveHydration {
        inner: &hydrator,
        generations: &fixture.tools,
        registry: Arc::clone(&fixture.registry),
    };
    let mut copy = fixture.registry.read().await.config_servers["srv-cfg"].clone();
    assert!(!live.hydrate(&mut copy).await);
    assert_eq!(copy.fields.client_id, None);
    let held = fixture.registry.read().await;
    let entry = &held.config_servers["srv-cfg"];
    assert_eq!(entry.fields.client_id.as_deref(), Some("hydrated"));
}

use super::ports::LiveHydration;
use axum::Router;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;

async fn delayed_spec(
    tasks: &mut JoinSet<()>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/spec.json",
        get(move || async move {
            entered.notify_one();
            release.notified().await;
            r#"{"paths":{"/later":{"get":{"operationId":"later"}}}}"#
        }),
    );
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}/spec.json")
}

#[tokio::test]
async fn superseded_reload_drops_specs() {
    let mut tasks = JoinSet::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let delayed = delayed_spec(&mut tasks, Arc::clone(&entered), Arc::clone(&release)).await;
    let fixture = test_fixture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    let mut first = row(PLAIN_ROW);
    first.alias = Some("old".to_owned());
    first.spec_path = Some(corpus("petstore.json"));
    let mut later = row(PLAIN_ROW);
    later.server_id = "second".to_owned();
    later.spec_path = Some(delayed);
    fixture.rows.set(vec![first.clone(), later]);
    let replace = async {
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        mutator.add(&first).await.unwrap();
        assert!(fixture.tools.tools().contains("old-listpets"));
        mutator.remove(&first).await;
        fixture.rows.set(Vec::new());
        mutator.reload_and_prune_owners().await.unwrap();
        assert!(fixture.tools.tools().is_empty());
        release.notify_one();
    };
    let (result, ()) = tokio::join!(mutator.reload_and_prune_owners(), replace);
    result.unwrap();
    fixture.settle().await;
    assert!(fixture.db_ids().await.is_empty());
    assert!(fixture.tools.tools().is_empty());
    assert!(fixture.owners.read().unwrap().mapping.is_empty());
    tasks.shutdown().await;
}

async fn delayed_row(
    tasks: &mut JoinSet<()>,
    fetching: &Arc<Notify>,
    finish: &Arc<Notify>,
    id: &str,
) -> McpServerTable {
    let mut entry = row(PLAIN_ROW);
    entry.server_id = id.to_owned();
    entry.alias = Some(id.to_owned());
    entry.spec_path = Some(delayed_spec(tasks, Arc::clone(fetching), Arc::clone(finish)).await);
    entry
}

#[tokio::test]
async fn newer_reload_reserves_its_turn() {
    let mut tasks = JoinSet::new();
    let fetching = Arc::new(Notify::new());
    let finish_old = Arc::new(Notify::new());
    let finish_new = Arc::new(Notify::new());
    let old = delayed_row(&mut tasks, &fetching, &finish_old, "old").await;
    let new = delayed_row(&mut tasks, &fetching, &finish_new, "fresh").await;
    let fixture = test_fixture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    fixture.rows.set(vec![old.clone()]);
    let periodic = async {
        mutator.reload().await.unwrap();
        assert!(fixture.db_ids().await.is_empty());
        assert!(fixture.tools.tools().is_empty());
        finish_new.notify_one();
    };
    let admin = async {
        fetching.notified().await;
        mutator.remove(&old).await;
        fixture.rows.set(vec![new]);
        let release = async {
            fetching.notified().await;
            finish_old.notify_one();
        };
        let (result, ()) = tokio::join!(mutator.reload_and_prune_owners(), release);
        result.unwrap();
    };
    Box::pin(timeout(Duration::from_secs(10), async {
        tokio::join!(periodic, admin)
    }))
    .await
    .unwrap();
    fixture.settle().await;
    assert_eq!(fixture.db_ids().await, strings(&["fresh"]));
    assert!(fixture.tools.tools().contains("fresh-later"));
    assert!(!fixture.tools.tools().contains("old-later"));
    tasks.shutdown().await;
}
