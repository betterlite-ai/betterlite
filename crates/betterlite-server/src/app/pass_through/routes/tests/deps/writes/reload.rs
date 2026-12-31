use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::post;
use axum::{Json as JsonBody, Router};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::sections::settings::{FieldSource, JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::{
    SecretLookup,
    ports::{OidcHttp, OidcHttpError, OidcRequest, OidcResponse},
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::db_row_decrypt::{
    env::decrypt_and_export_env, warnings::Warnings,
};
use deadpool_postgres::Client;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::sync::mpsc::{Receiver, channel};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::super::listen;
use super::{
    CREATED, CREATED_PATH, FIELD, PATH, SECOND, SECOND_PATH, STORED_SQL, create_request, database,
    drained, fixture_writer, served_live, set_parallel_limit, stored,
};
use crate::app::pass_through::mount;
use crate::app::pass_through::routes::deps::writes::{Writer, routes};
use crate::proxy_config_state::database::ConfigSectionTransaction as _;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::routes::tests::{empty_config, executor_and_shared};
use crate::shared_ports::tests::support::value;
use crate::state::ServerState;
use crate::state::shared::Shared;

fn configured_state<F>(store: &Arc<PostgresStore>, configure: F) -> Arc<ServerState>
where
    F: FnOnce(&mut Shared),
{
    let config = empty_config();
    let routed = RoutedStores::writer_only(Arc::clone(store));
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), Some(routed));
    configure(&mut shared);
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

const FILE_PATH: &str = "/writes-file";
const FILE_CONFIG: &str = r#"{"general_settings": {"pass_through_endpoints": [{"path": "/writes-file", "target": "http://127.0.0.1:9/file"}]}}"#;
const CACHED_KEY: &str = "litellm_config:param:general_settings";

#[tokio::test]
async fn a_write_keeps_the_other_stored_settings_drops_the_cached_row_and_lists_the_file_entries() {
    let (fixture, store) = database().await;
    let state = configured_state(&store, |shared| {
        let mut file = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
        file.replace_snapshot(&serde_json::from_str(FILE_CONFIG).unwrap());
        shared.proxy_config = Arc::new(file);
    });
    set_parallel_limit(&state).await;
    let cache = &state.shared.config_sync.config_cache;
    let options = CacheOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    cache
        .async_set_cache(CACHED_KEY, &Json::Bool(true), options)
        .await;
    let writer = Arc::new(Writer::new(Arc::clone(&state)));
    let response = routes(Arc::clone(&writer))
        .oneshot(create_request(CREATED))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(cache.async_get_cache(CACHED_KEY, true).await.is_none());
    check_file_entries(&state).await;
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

async fn check_file_entries(state: &ServerState) {
    let settings = &state.shared.general_settings;
    let live = settings.state.config.lock().await;
    let kept = live.general_settings.resolution("max_parallel_requests");
    assert_eq!(kept.source(), FieldSource::Db);
    let listed = live
        .general_settings
        .get(FIELD)
        .unwrap()
        .as_array()
        .unwrap();
    let paths: Vec<_> = listed.iter().map(|entry| entry.get("path")).collect();
    let created = JsonValue::from(CREATED_PATH);
    let declared = JsonValue::from(FILE_PATH);
    assert_eq!(paths, [Some(&created), Some(&declared)]);
    drop(live);
}

async fn header_probe(serving: &mut JoinSet<()>) -> (SocketAddr, Receiver<bool>) {
    let (send, received) = channel(1);
    let provider = Router::new().route(
        "/data",
        post(move |headers: HeaderMap| async move {
            send.send(
                headers
                    .get(header::AUTHORIZATION)
                    .is_some_and(|value| value == "Bearer rotated"),
            )
            .await
            .unwrap();
            JsonBody(BTreeMap::from([("ok", true)]))
        }),
    );
    let address = listen(provider, serving).await;
    (address, received)
}

async fn reload_environment(state: &ServerState, store: &PostgresStore) {
    let section = Section::EnvironmentVariables;
    let values = BTreeMap::from([("UPSTREAM_KEY".to_owned(), JsonValue::from("rotated"))]);
    let mut session = store.session().await.unwrap();
    let tx = session.transaction().await.unwrap();
    tx.write_values(section, &values).await.unwrap();
    tx.commit().await.unwrap();
    drop(session);
    let shared = &state.shared;
    let db = shared.general_settings.state.database.as_ref().unwrap();
    let row = db.rows.config_param(section.name()).await.unwrap().unwrap();
    let mut env = shared.live_secrets.environment.lock().await;
    let exported = decrypt_and_export_env(
        row.as_object().unwrap(),
        true,
        &shared.config_sync.cipher,
        &mut env,
        &Warnings::default(),
    );
    assert!(exported.contains_key("UPSTREAM_KEY"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrelated_write_forwards_the_reloaded_environment_header() {
    let (fixture, store, writer) = fixture_writer().await;
    let mut serving = JoinSet::new();
    let (address, mut received) = header_probe(&mut serving).await;
    let app = mount(Router::new(), &writer.state);
    let env = &writer.state.shared.live_secrets.environment;
    env.lock()
        .await
        .insert("UPSTREAM_KEY".to_owned(), "initial".to_owned());
    let body = format!(
        r#"{{"path":"/relay","target":"http://{address}/data","headers":{{"Authorization":"Bearer os.environ/UPSTREAM_KEY"}}}}"#
    );
    let request = Request::post(PATH)
        .extension(master_caller())
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    reload_environment(&writer.state, &store).await;
    let second = app.clone().oneshot(create_request(SECOND)).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let relay = Request::post("/relay")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(app.oneshot(relay).await.unwrap().status(), StatusCode::OK);
    let forwarded = timeout(Duration::from_secs(3), received.recv())
        .await
        .unwrap();
    assert_eq!(forwarded, Some(true));
    drained(&writer).await;
    fixture.close_async().await.unwrap();
}

const OIDC_ENDPOINT: &str = r#"{"path":"/slow","target":"http://127.0.0.1:9","headers":{"Authorization":"Bearer os.environ/oidc/google/relay"}}"#;

enum OidcReply {
    Token,
    Stalled(Arc<Notify>),
}

impl OidcHttp for OidcReply {
    fn get(&self, request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            match self {
                Self::Token => Ok(OidcResponse {
                    status: 200,
                    body: b"relay-token".to_vec(),
                }),
                Self::Stalled(started) => {
                    started.notify_one();
                    sleep(request.timeouts.read.min(Duration::from_secs(8))).await;
                    Err(OidcHttpError::Request {
                        message: "deadline".to_owned(),
                    })
                }
            }
        })
    }
}

fn oidc_writer(store: &Arc<PostgresStore>, reply: OidcReply) -> Writer {
    let state = configured_state(store, |shared| {
        let mut lookup = SecretLookup::environment_only();
        lookup.oidc_http = Arc::new(reply);
        shared.live_secrets.lookup = Arc::new(lookup);
    });
    Writer::new(state)
}

#[tokio::test]
async fn a_completed_header_lookup_caches_its_token_for_later_writes() {
    let (fixture, store) = database().await;
    let writer = Arc::new(oidc_writer(&store, OidcReply::Token));
    let response = routes(Arc::clone(&writer))
        .oneshot(create_request(OIDC_ENDPOINT))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drained(&writer).await;
    let cache = &writer.state.shared.live_secrets.lookup.oidc_cache;
    assert!(cache.lock().unwrap().contains_key("oidc/google/relay"));
    fixture.close_async().await.unwrap();
}

async fn edit_body(client: &mut Client, publishing: bool, endpoint: &'static str) -> &'static str {
    if publishing {
        let seed = client.transaction().await.unwrap();
        let entries = JsonValue::Array(vec![value(endpoint)]);
        let row = BTreeMap::from([(FIELD.to_owned(), entries)]);
        seed.write_values(Section::GeneralSettings, &row)
            .await
            .unwrap();
        seed.commit().await.unwrap();
        SECOND
    } else {
        endpoint
    }
}

#[rstest]
#[case::editing(false)]
#[case::publishing(true)]
#[tokio::test]
async fn a_stalled_lookup_releases_the_row_and_drains_on_shutdown(#[case] publishing: bool) {
    let (fixture, store) = database().await;
    let started = Arc::new(Notify::new());
    let mut base = oidc_writer(&store, OidcReply::Stalled(Arc::clone(&started)));
    base.lookup_wait = Duration::from_secs(2);
    let writer = Arc::new(base);
    let mut client = store.session().await.unwrap();
    let body = edit_body(&mut client, publishing, OIDC_ENDPOINT).await;
    let sent = routes(Arc::clone(&writer)).oneshot(create_request(body));
    assert!(sent.now_or_never().is_none());
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let tx = client.transaction().await.unwrap();
    timeout(
        Duration::from_secs(1),
        tx.lock_section(Section::GeneralSettings),
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    drained(&writer).await;
    assert!(!served_live(&writer.state, "/slow"));
    let rows = client.query(STORED_SQL, &[]).await.unwrap();
    assert_eq!(rows.len(), usize::from(publishing));
    drop(client);
    fixture.close_async().await.unwrap();
}

#[cfg(target_os = "linux")]
#[rstest]
#[case::editing(false)]
#[case::publishing(true)]
#[tokio::test]
async fn a_pipe_cannot_hold_the_file_reader_open_during_shutdown(#[case] publishing: bool) {
    use std::io::pipe;
    use std::os::fd::AsRawFd as _;

    let (fixture, store, base) = fixture_writer().await;
    let writer = Arc::new(base);
    let (reader, sender) = pipe().unwrap();
    let path = format!("/proc/self/fd/{}", reader.as_raw_fd());
    let environment = &writer.state.shared.live_secrets.environment;
    environment
        .lock()
        .await
        .insert("RELAY_FILE".to_owned(), path);
    let body = r#"{"path":"/pipe","target":"http://127.0.0.1:9","headers":{"Authorization":"Bearer os.environ/oidc/env_path/RELAY_FILE"}}"#;
    let mut client = store.session().await.unwrap();
    let request = edit_body(&mut client, publishing, body).await;
    let edit = routes(Arc::clone(&writer)).oneshot(create_request(request));
    let refused = timeout(Duration::from_secs(3), edit)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    drained(&writer).await;
    drop(sender);
    assert!(!served_live(&writer.state, "/pipe"));
    assert!(!served_live(&writer.state, SECOND_PATH));
    if publishing {
        // The second endpoint has committed by the time the stored headers are checked.
        assert!(stored(&store).await.contains(SECOND_PATH));
    } else {
        assert!(client.query(STORED_SQL, &[]).await.unwrap().is_empty());
    }
    drop(client);
    fixture.close_async().await.unwrap();
}
