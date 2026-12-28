use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Extension, Router,
    http::{Method, StatusCode},
    routing,
};
use betterlite_secret_managers::{
    secret_contracts::{
        BaseSecretManager as _, options::SecretOptions, stored_keys::StoredKeyWriter,
    },
    secret_read_dispatch::http_transport::{
        ExchangeFuture, HttpError, HttpExchange, HttpRequest, HttpResponse,
    },
    secret_read_dispatch::protocols::SyncSecretReader as _,
    secret_types::KeyManagementSystem,
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::config_override_support::environment::EnvironmentSnapshot;
use betterlite_server_ops::settings_api::SettingsState;
use betterlite_server_ops::vault_config_routes::{self, PROBE_PATH};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{MASTER, ServerState, config, send, settings, state_for};

struct Probe;
impl HttpExchange for Probe {
    fn send(&self, request: HttpRequest) -> ExchangeFuture<'_> {
        assert_eq!(request.url, "https://vault.test/v1/auth/token/lookup-self");
        Box::pin(async {
            Ok(HttpResponse {
                status: 200,
                body: Vec::new(),
            })
        })
    }
    fn send_blocking(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
        Err(HttpError::BlockingInAsyncRuntime)
    }
}

fn assert_selected_writer(state: &ServerState, client: &Arc<dyn StoredKeyWriter>) {
    let active = state.shared.secrets.manager.read().unwrap();
    let writer = active.as_ref().unwrap().writer.as_ref().unwrap();
    assert!(Arc::ptr_eq(writer, client));
}

#[tokio::test]
async fn oneshot_vault_serves_uncached_live_and_async_reads() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let vault = Router::new()
        .route(
            "/v1/secret/data/REDIS_HOST",
            routing::get(|| async { r#"{"data":{"data":{"key":"redis.internal"}}}"# }),
        )
        .route(
            "/v1/secret/data/CACHE_HOST",
            routing::get(|| async { r#"{"data":{"data":{"key":"cache.internal"}}}"# }),
        );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, vault).await.unwrap() });
    let state = state_for(&config(MASTER));
    let ports = settings::build(&state);
    let env = EnvironmentSnapshot {
        values: BTreeMap::from([
            ("HCP_VAULT_ADDR".to_owned(), address),
            ("HCP_VAULT_TOKEN".to_owned(), "token".to_owned()),
        ]),
    };
    let client = {
        let mut runtime = ports.vault.runtime.lock().unwrap();
        let control = &mut runtime.control;
        control
            .initialize(KeyManagementSystem::HashicorpVault, &env)
            .unwrap();
        control.vault_client().unwrap()
    };
    let live = state
        .shared
        .live_secrets
        .secret_str("REDIS_HOST")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.expose_secret(), "redis.internal");
    let direct = client
        .async_read_secret("CACHE_HOST", SecretOptions::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(direct.expose_secret(), "cache.internal");
    tasks.shutdown().await;
}

#[rstest]
#[case::vault(KeyManagementSystem::HashicorpVault, "HCP_VAULT_TOKEN")]
#[case::cyberark(KeyManagementSystem::Cyberark, "CYBERARK_API_KEY")]
#[case::unsupported(KeyManagementSystem::Local, "unsupported override manager")]
#[tokio::test]
async fn oneshot_failed_override_keeps_the_selected_reader_and_writer(
    #[case] kind: KeyManagementSystem,
    #[case] reason: &str,
) {
    let state = state_for(&config(MASTER));
    let ports = settings::build(&state);
    let env = EnvironmentSnapshot {
        values: BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "token".to_owned())]),
    };
    let mut vault = ports.vault.runtime.lock().unwrap();
    let control = &mut vault.control;
    control
        .initialize(KeyManagementSystem::HashicorpVault, &env)
        .unwrap();
    let original = control.vault_client().unwrap();
    let failure = control
        .initialize(kind, &EnvironmentSnapshot::default())
        .unwrap_err();
    assert!(failure.message.contains(reason));
    assert_eq!(
        control.active_manager(),
        Some(KeyManagementSystem::HashicorpVault)
    );
    assert!(Arc::ptr_eq(&original, &control.vault_client().unwrap()));
    let writer: Arc<dyn StoredKeyWriter> = original;
    assert_selected_writer(&state, &writer);
}

#[tokio::test]
async fn oneshot_probes_follow_managers_selected_before_mount_and_on_reload() {
    let state = state_for(&config(MASTER));
    let startup = settings::build(&state);
    let env = EnvironmentSnapshot {
        values: BTreeMap::from([
            ("HCP_VAULT_ADDR".to_owned(), "https://vault.test".to_owned()),
            ("HCP_VAULT_TOKEN".to_owned(), "token".to_owned()),
            ("CYBERARK_API_KEY".to_owned(), "secret".to_owned()),
        ]),
    };
    let mut mounted = mount_with_vault(&state, &startup, &env);
    mounted.vault.exchange = Arc::new(Probe);
    let app = vault_config_routes::router(mounted.vault).layer(Extension(master_caller()));
    let (status, _) = send(&app, Method::POST, PROBE_PATH, None, "").await;
    assert_eq!(status, StatusCode::OK);
    let replaced = {
        let mut cyber = startup.cyberark.runtime.lock().unwrap();
        cyber
            .control
            .initialize(KeyManagementSystem::Cyberark, &env)
            .unwrap();
        cyber.control.cyberark_client().unwrap()
    };
    let current = mounted
        .cyberark
        .runtime
        .lock()
        .unwrap()
        .control
        .cyberark_client()
        .unwrap();
    assert!(Arc::ptr_eq(&replaced, &current));
    assert!(Arc::clone(&replaced).vault_client().is_none());
    let cyberark_writer: Arc<dyn StoredKeyWriter> = replaced;
    assert_selected_writer(&state, &cyberark_writer);
    let (again, _) = send(&app, Method::POST, PROBE_PATH, None, "").await;
    assert_eq!(again, StatusCode::BAD_REQUEST);
}

fn mount_with_vault(
    state: &Arc<ServerState>,
    startup: &SettingsState,
    environment: &EnvironmentSnapshot,
) -> SettingsState {
    let installed = {
        let mut vault = startup.vault.runtime.lock().unwrap();
        vault
            .control
            .initialize(KeyManagementSystem::HashicorpVault, environment)
            .unwrap();
        vault.control.vault_client().unwrap()
    };
    let mounted = settings::build(state);
    let active = mounted
        .vault
        .runtime
        .lock()
        .unwrap()
        .control
        .vault_client()
        .unwrap();
    assert!(Arc::ptr_eq(&installed, &active));
    assert!(Arc::clone(&installed).cyberark_client().is_none());
    let vault_writer: Arc<dyn StoredKeyWriter> = installed;
    assert_selected_writer(state, &vault_writer);
    mounted
}
