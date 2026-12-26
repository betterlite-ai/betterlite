#![cfg(test)]

mod ports;

use self::ports::{Data, ports};
use super::dashboard::Database;
use super::settings::Generation;
use super::{Services, public_routes, routes};
use crate::config_override_support::environment::{EnvironmentBatch, RuntimeEnvironment};
use crate::key_create_caller::CreateCaller;
use crate::python_hooks::PythonHooks;
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::sso_login_entry::verifier::VerifierStore as _;
use crate::sso_pkce::verifier_cache::{PkceCacheKind, VerifierCache as _};
use crate::sso_settings_routes::state::{SharedRuntimeEnvironment, SsoEnvironment as _};
use crate::sso_user_sync::service::SsoUserLookup;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::microsoft_group_sync::load_graph_settings;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::auth_context::master_key_context;
use futures_util::poll;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;
use tower::ServiceExt as _;

const CONFIG: &str = "general_settings: {master_key: test-master}";
const LOGIN: &str = "/sso/key/generate";
const CALLBACK: &str = "/sso/callback?state=xyz&code=ok";

pub(crate) struct App {
    pub(crate) services: Services,
    data: Arc<Data>,
    settings: watch::Sender<Arc<Generation>>,
    pub(crate) env: Arc<SharedRuntimeEnvironment>,
}

async fn generation(
    source: &str,
    general: SettingsStore,
    hooks: &PythonHooks,
) -> (Arc<Generation>, Arc<SharedRuntimeEnvironment>) {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(source)
    .unwrap();
    let graph = load_graph_settings(source, &lookup).unwrap();
    let runtime = RuntimeEnvironment {
        boot: lookup,
        overlay: BTreeMap::new(),
    };
    Generation::load(Arc::new(config), general, runtime, graph, hooks)
        .await
        .unwrap()
}

pub(crate) async fn setup(connected: bool) -> App {
    setup_cache(connected, None, None).await
}

pub(crate) async fn setup_cli(store: PostgresStore, lookup: Arc<dyn SsoUserLookup>) -> App {
    let app = setup_cache(true, None, Some((store, lookup))).await;
    publish(&app.env, &[("CLI_SSO_CLAIM_MAP", Some("id->org.login"))]);
    app
}

async fn setup_cache(
    connected: bool,
    redis: Option<Arc<Data>>,
    cli: Option<(PostgresStore, Arc<dyn SsoUserLookup>)>,
) -> App {
    let general = SettingsStore::from(Section::GeneralSettings);
    let (boot, env) = generation(CONFIG, general, &PythonHooks::new(None)).await;
    let data = Arc::new(Data::default());
    let database = connected.then(|| test_database(&data));
    let mut dependencies = ports(&boot.config, &data, redis, database);
    if let Some((store, lookup)) = cli {
        Arc::get_mut(&mut dependencies.assertions).unwrap().rows =
            Some(PostgresAssertionRows { store });
        Arc::get_mut(dependencies.database.as_mut().unwrap())
            .unwrap()
            .lookup = lookup;
    }
    let (settings, current) = watch::channel(boot);
    App {
        services: dependencies.services(current),
        data,
        settings,
        env,
    }
}

fn test_database(data: &Arc<Data>) -> Arc<Database<Data, Data>> {
    let auth = proxy_admin().unwrap();
    Arc::new(Database {
        rows: Arc::<Data>::clone(data),
        effects: Arc::clone(data),
        lookup: Arc::<Data>::clone(data),
        writes: Arc::<Data>::clone(data),
        cache: Arc::<Data>::clone(data),
        duplicates: Arc::<Data>::clone(data),
        team_rows: Arc::<Data>::clone(data),
        team_adder: Arc::<Data>::clone(data),
        org_adder: Arc::<Data>::clone(data),
        enroller: Arc::clone(data),
        keys: Arc::<Data>::clone(data),
        experimental: Arc::<Data>::clone(data),
        zones: TimeZoneDatabase::from_env(),
        caller: CreateCaller::from_auth(&auth).unwrap(),
        auth,
    })
}

async fn send(router: &Router, method: Method, path: &str, authenticated: bool) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("https://proxy.example{path}"))
        .header(header::COOKIE, "sso_state=xyz; litellm_oauth_state=xyz")
        .body(Body::empty())
        .unwrap();
    if authenticated {
        let key = SecretString::from("test-master");
        request
            .extensions_mut()
            .insert(master_key_context(Some(&key), &key).unwrap().unwrap());
    }
    router.clone().oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

pub(crate) fn publish(env: &SharedRuntimeEnvironment, values: &[(&str, Option<&str>)]) {
    let changes = values
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.map(str::to_owned)))
        .collect();
    env.apply(&EnvironmentBatch { changes });
}

#[rstest]
#[case::entry(LOGIN, 200)]
#[case::poll("/sso/cli/poll/handle", 400)]
#[case::callback("/sso/callback?error=denied", 401)]
#[case::database("/sso/callback", 500)]
#[case::saml("/sso/saml/login", 501)]
#[case::metadata("/sso/saml/metadata", 501)]
#[tokio::test]
async fn public_handlers(#[case] path: &str, #[case] status: u16) {
    let app = setup(false).await;
    let public = public_routes(&app.services).unwrap();
    let protected = routes(&app.services).unwrap();
    assert_eq!(
        send(&protected, Method::GET, path, false).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&public, Method::GET, path, false)
            .await
            .status()
            .as_u16(),
        status
    );
}

// the ACS route is public, and without a database it answers before it reads the form
#[rstest]
#[case::without_database(false, 500)]
#[case::without_saml_response(true, 400)]
#[tokio::test]
async fn saml_callback_is_public(#[case] connected: bool, #[case] status: u16) {
    let app = setup(connected).await;
    let public = public_routes(&app.services).unwrap();
    let protected = routes(&app.services).unwrap();
    let path = "/sso/saml/callback";
    assert_eq!(
        send(&protected, Method::POST, path, false).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&public, Method::POST, path, false)
            .await
            .status()
            .as_u16(),
        status
    );
}

#[rstest]
#[case::settings("/sso/get/ui_settings", true, 401, 200)]
#[case::readiness("/sso/readiness", true, 401, 200)]
#[case::debug_login("/sso/debug/login", false, 404, 200)]
#[case::debug_callback("/sso/debug/callback", false, 404, 400)]
#[tokio::test]
async fn status_and_debug_gates(
    #[case] path: &str,
    #[case] keyed: bool,
    #[case] initial: u16,
    #[case] enabled: u16,
) {
    let app = setup(false).await;
    let protected = routes(&app.services).unwrap();
    let public = public_routes(&app.services).unwrap();
    // LiteLLM keys the status pair and serves the debug pair with no key
    let (serving, other) = if keyed {
        (protected, public)
    } else {
        (public, protected)
    };
    assert_eq!(
        send(&serving, Method::GET, path, false)
            .await
            .status()
            .as_u16(),
        initial
    );
    publish(&app.env, &[("ENABLE_SSO_DEBUG", Some("true"))]);
    assert_eq!(
        send(&other, Method::GET, path, true).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&serving, Method::GET, path, keyed)
            .await
            .status()
            .as_u16(),
        enabled
    );
}

#[derive(Deserialize)]
struct Started {
    login_id: String,
}

#[tokio::test]
async fn public_cli_login() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let response = send(&public, Method::POST, "/sso/cli/start", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    let started: Started = serde_json::from_str(&text(response).await).unwrap();
    let path = format!("/sso/cli/complete/{}", started.login_id);
    let pending = send(&public, Method::POST, &path, false).await;
    assert_eq!(pending.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        text(pending).await,
        r#"{"detail":"CLI login is not ready"}"#
    );
    let invalid = send(&public, Method::POST, "/sso/cli/complete/handle", false).await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        text(invalid).await,
        r#"{"detail":"Invalid CLI login session id"}"#
    );
    let entry = format!("{LOGIN}?source=litellm-cli&key={}", started.login_id);
    let form = send(&public, Method::GET, &entry, false).await;
    assert_eq!(form.status(), StatusCode::OK);
    assert!(text(form).await.contains("<form"));
}

#[rstest]
#[case::alias(Method::GET, "/google-login/key/generate")]
#[tokio::test]
async fn unregistered_paths(#[case] method: Method, #[case] path: &str) {
    let app = setup(true).await;
    let merged = routes(&app.services)
        .unwrap()
        .merge(public_routes(&app.services).unwrap());
    assert_eq!(
        send(&merged, method, path, true).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn published_settings() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let form = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(form.status(), StatusCode::OK);
    assert!(text(form).await.contains("<form"));
    publish(
        &app.env,
        &[
            ("MICROSOFT_CLIENT_ID", Some("first")),
            ("MICROSOFT_CLIENT_SECRET", Some("credential")),
            ("PROXY_BASE_URL", Some("https://external.test")),
        ],
    );
    let first = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let target = first.headers()[header::LOCATION].to_str().unwrap();
    assert!(target.contains("client_id=first"));
    assert!(target.contains("https%3A%2F%2Fexternal.test%2Fsso%2Fcallback"));
    check_status(&app).await;
    publish(&app.env, &[("MICROSOFT_CLIENT_ID", None)]);
    assert_eq!(
        send(&public, Method::GET, LOGIN, false).await.status(),
        StatusCode::OK
    );
}

async fn check_status(app: &App) {
    let status = routes(&app.services).unwrap();
    assert_eq!(
        send(&status, Method::GET, "/sso/readiness", true)
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    publish(&app.env, &[("MICROSOFT_TENANT", Some("tenant"))]);
    assert_eq!(
        send(&status, Method::GET, "/sso/readiness", true)
            .await
            .status(),
        StatusCode::OK
    );
    let body = text(send(&status, Method::GET, "/sso/get/ui_settings", true).await).await;
    assert!(body.contains(r#""SSO_ENABLED":true"#));
    assert!(body.contains(r#""NUM_SPEND_LOGS_ROWS":47"#));
}

#[tokio::test]
async fn refresh_and_unavailable_hook() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let mut general = SettingsStore::from(Section::GeneralSettings);
    general
        .insert(
            "custom_ui_sso_sign_in_handler",
            JsonValue::String("not.importable".to_owned()),
        )
        .unwrap();
    let hooks = PythonHooks::new(None);
    let (changed, _) = generation(CONFIG, general, &hooks).await;
    app.settings.send(changed).unwrap();
    let refused = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(text(refused).await.contains("internal_server_error"));
    let bare = SettingsStore::from(Section::GeneralSettings);
    let (missing, _) = generation("{}", bare, &hooks).await;
    app.settings.send(missing).unwrap();
    let page = send(&public, Method::GET, LOGIN, false).await;
    assert!(text(page).await.contains("LITELLM_MASTER_KEY"));
}

#[tokio::test]
async fn rejects_invalid_overlay() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    publish(&app.env, &[("DISABLE_ADMIN_UI", Some("invalid"))]);
    assert_eq!(
        send(&public, Method::GET, LOGIN, false).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    publish(&app.env, &[("DISABLE_ADMIN_UI", None)]);
    assert_eq!(
        send(&public, Method::GET, LOGIN, false).await.status(),
        StatusCode::OK
    );
}

pub(crate) struct Provider {
    pub(crate) token: Serving,
    pub(crate) profile: Serving,
}

fn endpoint(document: &str) -> Serving {
    let answer = reply("200 OK", &[("content-type", "application/json")], document);
    serve(answer, Duration::ZERO).unwrap()
}

pub(crate) fn provider(env: &SharedRuntimeEnvironment, name: &str) -> Provider {
    let token = endpoint(&format!(r#"{{"access_token":"bearer-{name}"}}"#));
    let profile = endpoint(&format!(
        r#"{{"preferred_username":"{name}","email":"{name}@example.org"}}"#
    ));
    publish(
        env,
        &[
            ("GENERIC_CLIENT_ID", Some(name)),
            ("GENERIC_CLIENT_SECRET", Some(&format!("secret-{name}"))),
            (
                "GENERIC_AUTHORIZATION_ENDPOINT",
                Some("https://idp.example/authorize"),
            ),
            (
                "GENERIC_TOKEN_ENDPOINT",
                Some(&format!("http://{}/token", token.address)),
            ),
            (
                "GENERIC_USERINFO_ENDPOINT",
                Some(&format!("http://{}/profile", profile.address)),
            ),
            ("PROXY_BASE_URL", Some(&format!("https://{name}.example"))),
        ],
    );
    Provider { token, profile }
}

fn check_exchange(provider: Provider, name: &str, response: &Response) {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let redirect = response.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(
        redirect,
        format!("https://{name}.example/ui/?login=success")
    );
    let credentials = STANDARD.encode(format!("{name}:secret-{name}"));
    let token = provider.token.finish().unwrap();
    assert!(token.head.contains(&format!("Basic {credentials}")));
    assert!(
        token
            .body
            .contains(&format!("{name}.example%2Fsso%2Fcallback"))
    );
    let info = provider.profile.finish().unwrap();
    assert!(info.head.contains(&format!("Bearer bearer-{name}")));
}

#[tokio::test]
async fn overlapping_callbacks() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let first = provider(&app.env, "first");
    app.data.pause.store(true, Ordering::SeqCst);
    let mut in_flight = pin!(send(&public, Method::GET, CALLBACK, false));
    assert!(poll!(&mut in_flight).is_pending());
    assert_eq!(app.data.reads.load(Ordering::SeqCst), 1);
    let second = provider(&app.env, "second");
    let completed = send(&public, Method::GET, CALLBACK, false).await;
    check_exchange(second, "second", &completed);
    let bare = SettingsStore::from(Section::GeneralSettings);
    let (replacement, _) = generation("{}", bare, &PythonHooks::new(None)).await;
    app.settings.send(replacement).unwrap();
    app.data.resume.notify_one();
    check_exchange(first, "first", &in_flight.await);
    let next = send(&public, Method::GET, LOGIN, false).await;
    assert!(text(next).await.contains("LITELLM_MASTER_KEY"));
    assert_eq!(app.data.reads.load(Ordering::SeqCst), 2);
    assert_eq!(*app.data.users.lock().unwrap(), ["second", "first"]);
}

#[tokio::test]
async fn custom_post_login() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    fs::write(&path, CONFIG).unwrap();
    fs::write(
        dir.path().join("assembled.py"),
        r#"async def post(identity):
    return {"user_id": identity.id, "models": ["hook-" + identity.id]}
"#,
    )
    .unwrap();
    let hooks = PythonHooks::new(Some(path));
    let mut general = SettingsStore::from(Section::GeneralSettings);
    general
        .insert("custom_sso", JsonValue::String("assembled.post".to_owned()))
        .unwrap();
    let (loaded, env) = generation(CONFIG, general, &hooks).await;
    let fixture = provider(&env, "caller");
    app.settings.send(loaded).unwrap();
    let response = send(&public, Method::GET, CALLBACK, false).await;
    check_exchange(fixture, "caller", &response);
    assert_eq!(
        *app.data.models.lock().unwrap(),
        [JsonData::String("hook-caller".to_owned())]
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn saml_and_pkce_namespaces() {
    let app = setup(true).await;
    assert_eq!(app.data.kind(), PkceCacheKind::UserCache);
    let public = public_routes(&app.services).unwrap();
    let fixture = provider(&app.env, "proof");
    publish(
        &app.env,
        &[
            (
                "SAML_IDP_METADATA_URL",
                Some("https://idp.example/metadata"),
            ),
            ("GENERIC_CLIENT_USE_PKCE", Some("true")),
            ("GENERIC_CLIENT_STATE", Some("xyz")),
        ],
    );
    let response = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let target = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(target.contains("code_challenge="));
    check_verifier(&app.data);
    saml_endpoints(&public).await;
    let callback = send(&public, Method::GET, CALLBACK, false).await;
    assert_eq!(callback.status(), StatusCode::SEE_OTHER);
    let token = fixture.token.finish().unwrap();
    assert!(token.body.contains("code_verifier="));
    fixture.profile.finish().unwrap();
    assert!(app.data.verifiers.lock().unwrap().is_empty());
    assert_eq!(app.data.saml.lock().unwrap().len(), 1);
    publish(&app.env, &[("GENERIC_CLIENT_ID", None)]);
    let direct = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(direct.status(), StatusCode::SEE_OTHER);
    assert_eq!(app.data.saml.lock().unwrap().len(), 2);
}

fn check_verifier(data: &Data) {
    let only_expected_key = data
        .verifiers
        .lock()
        .unwrap()
        .keys()
        .map(String::as_str)
        .eq(["pkce_verifier:xyz"]);
    assert!(only_expected_key);
}

async fn saml_endpoints(public: &Router) {
    let saml = send(public, Method::GET, "/sso/saml/login", false).await;
    assert_eq!(saml.status(), StatusCode::SEE_OTHER);
    assert!(
        saml.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .starts_with("https://idp.example/sso?")
    );
    let meta = send(public, Method::GET, "/sso/saml/metadata", false).await;
    assert_eq!(meta.headers()[header::CONTENT_TYPE], "application/xml");
    assert!(
        text(meta)
            .await
            .contains("https://proof.example/sso/saml/callback")
    );
}

#[tokio::test]
async fn shared_cache_login_code() {
    let redis = Arc::new(Data::default());
    assert!(redis.shared_cache().is_none());
    let app = setup_cache(true, Some(Arc::clone(&redis)), None).await;
    let general = SettingsStore::from(Section::GeneralSettings);
    let source =
        "general_settings: {master_key: test-master, control_plane_url: 'https://control.example'}";
    let (fresh, env) = generation(source, general, &PythonHooks::new(None)).await;
    app.settings.send(fresh).unwrap();
    let public = public_routes(&app.services).unwrap();
    let idp = provider(&env, "control");
    publish(
        &env,
        &[
            ("GENERIC_CLIENT_USE_PKCE", Some("true")),
            ("GENERIC_CLIENT_STATE", Some("xyz")),
        ],
    );
    let response = send(&public, Method::GET, LOGIN, false).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(app.data.verifiers.lock().unwrap().is_empty());
    check_verifier(&redis);
    let request = Request::builder()
        .uri(format!("https://proxy.example{CALLBACK}"))
        .header(
            header::COOKIE,
            "litellm_oauth_state=xyz; litellm_cp_return_to=https://control.example/next",
        )
        .body(Body::empty())
        .unwrap();
    let result = public.oneshot(request).await.unwrap();
    assert_eq!(result.status(), StatusCode::SEE_OTHER);
    let redirect = result.headers()[header::LOCATION].to_str().unwrap();
    let code = redirect
        .strip_prefix("https://control.example/next?login=success&code=")
        .unwrap();
    assert_eq!(*redis.users.lock().unwrap(), [format!("login_code:{code}")]);
    assert!(redis.verifiers.lock().unwrap().is_empty());
    assert!(idp.token.finish().unwrap().body.contains("code_verifier="));
    idp.profile.finish().unwrap();
}

#[tokio::test]
async fn saml_disabled_by_update() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    publish(&app.env, &[("DISABLE_ADMIN_UI", Some("true"))]);
    let login = send(&public, Method::GET, "/sso/saml/login", false).await;
    assert_eq!(login.status(), StatusCode::OK);
    assert!(text(login).await.contains("Admin UI is Disabled"));
    let meta = send(&public, Method::GET, "/sso/saml/metadata", false).await;
    assert_eq!(meta.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn debug_callback_without_db() {
    let app = setup(false).await;
    let public = public_routes(&app.services).unwrap();
    let idp = provider(&app.env, "debug");
    publish(&app.env, &[("ENABLE_SSO_DEBUG", Some("true"))]);
    let response = send(
        &public,
        Method::GET,
        "/sso/debug/callback?code=ok&state=xyz",
        false,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await;
    assert!(page.contains("debug@example.org"));
    assert!(!page.contains("bearer-debug"));
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    assert!(app.data.users.lock().unwrap().is_empty());
}
