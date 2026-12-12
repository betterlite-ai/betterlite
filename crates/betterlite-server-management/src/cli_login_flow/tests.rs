#![cfg(test)]

mod redis;
use super::cache::{Local, Store, Stores, cached_json};
use super::start::rate_key;
use super::{Error, Flow, Login, cli_state, decode_cli_complete_form, decode_cli_flow, routes};
use crate::cli_login_pages::SUCCESS_PAGE;
use crate::sso::{public_routes, tests::setup};
use crate::sso_login_entry::state::SharedEntropy;
use crate::sso_pkce::VerifierEntropy;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::cli_login_flow::Settings;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_server_base::custom_url::CustomUrls;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tower::ServiceExt as _;

const ID: &str = "cli-Aa12_-Aa12_-";
const START: &str = "/sso/cli/start";
const COMPLETE: &str = "/sso/cli/complete/cli-Aa12_-Aa12_-";
const FORM: &str = "user_code=aBcd+2345&browser_complete_token=browser%2B1";
const EXPIRED: &str = concat!(
    "CLI login session not found or expired. Run `lite login` again. ",
    "If this happens immediately after starting a login, the proxy is likely running multiple ",
    "replicas without a shared cache; configure a Redis cache so every replica can see the login session."
);

struct Draws;

impl VerifierEntropy for Draws {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        match bytes.len() {
            24 => bytes.fill(255),
            32 => bytes.fill(254),
            8 => bytes.copy_from_slice(&[0, 1, 2, 3, 24, 25, 26, 255]),
            _ => return Err(getrandom::Error::UNSUPPORTED),
        }
        Ok(())
    }
}

#[derive(Default)]
struct Fake {
    count: AtomicU32,
    value: Mutex<Option<String>>,
    writes: AtomicU32,
    open: bool,
    write_failure: bool,
}

#[async_trait]
impl Store for Fake {
    async fn read(&self, key: &str) -> Result<Option<String>, Error> {
        assert_eq!(key, format!("cli_sso_session:flow:{ID}"));
        if self.open {
            return Err(Error::Circuit);
        }
        Ok(self.value.lock().unwrap().clone())
    }
    async fn write(&self, key: &str, json: String, ttl: u32) -> Result<(), Error> {
        assert_eq!(ttl, 600);
        assert!(key.starts_with("cli_sso_session:flow:cli-"));
        if self.open || self.write_failure {
            return Err(Error::Unavailable);
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        *self.value.lock().unwrap() = Some(json);
        Ok(())
    }
    async fn increment(&self, key: &str, ttl: u32) -> Result<u32, Error> {
        assert_eq!(ttl, 60);
        assert_eq!(
            key,
            format!(
                "cli_sso_session:flow:start_rate_limit:{}",
                hash_token("unknown")
            )
        );
        Ok(self.count.fetch_add(1, Ordering::Relaxed).saturating_add(1))
    }
}

fn login(cache: &Arc<Fake>) -> Login {
    let local: Arc<dyn Store> = Arc::<Fake>::clone(cache);
    Login {
        stores: Stores {
            local: Some(local),
            redis: None,
        },
        settings: Settings::default(),
        urls: CustomUrls::default(),
        entropy: SharedEntropy(Arc::new(Draws)),
    }
}

async fn post(state: &Login, path: &str, body: &'static str) -> Response {
    let request = Request::post(path)
        .header(header::HOST, "cli.example")
        .body(Body::from(body))
        .unwrap();
    routes(state.clone()).oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn error(response: Response, status: StatusCode, detail: &str) {
    assert_eq!(response.status(), status);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(text(response).await, format!(r#"{{"detail":"{detail}"}}"#));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    login_id: String,
    poll_secret: SecretString,
    user_code: String,
    expires_in: u32,
    verification_uri_complete: Option<String>,
}

#[tokio::test]
async fn start_returns_secrets_once() {
    let cache = Arc::new(Fake::default());
    let state = login(&cache);
    let response = post(&state, START, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let body = text(response).await;
    assert!(!body.contains("verification_uri_complete"));
    let start: Started = serde_json::from_str(&body).unwrap();
    assert_eq!(start.login_id, format!("cli-{}", "_".repeat(32)));
    assert_eq!(
        start.poll_secret.expose_secret(),
        URL_SAFE_NO_PAD.encode([254_u8; 32])
    );
    assert_eq!(start.user_code, "ABCD-2349");
    assert_eq!(start.expires_in, 600);
    let stored = cache.value.lock().unwrap().clone().unwrap();
    let flow = decode_cli_flow(stored.as_bytes()).unwrap();
    assert!(flow.verify_poll_secret(Some(&start.poll_secret)));
    assert!(!flow.verify_poll_secret(None));
    assert!(!flow.verify_poll_secret(Some(&SecretString::from("incorrect"))));
    assert_eq!(
        flow.user_code_hash.as_deref(),
        Some(hash_token("ABCD2349").as_str())
    );
    assert!(!flow.sso_complete);
    assert!(!flow.user_code_verified);
    assert!(flow.session_data.is_none());
    assert!(!stored.contains("browser_complete_token"));
    assert!(stored.contains("\"session_data\":null"));
    assert!(!stored.contains(start.poll_secret.expose_secret()));
    assert!(!stored.contains(&start.user_code));
}

#[tokio::test]
async fn complete_uri_uses_proxy_base() {
    let mut state = login(&Arc::new(Fake::default()));
    state.settings.complete_uri = true;
    state.urls.proxy_base_url = Some("https://proxy.example/base/".to_owned());
    let response = post(&state, START, "").await;
    let start: Started = serde_json::from_str(&text(response).await).unwrap();
    assert_eq!(
        start.verification_uri_complete.unwrap(),
        format!(
            "https://proxy.example/base/sso/key/generate?source=litellm-cli&key={}&user_code=ABCD-2349",
            start.login_id
        )
    );
}

#[tokio::test]
async fn limit_before_generating() {
    let cache = Arc::new(Fake::default());
    cache.count.store(29, Ordering::Relaxed);
    let state = login(&cache);
    assert_eq!(post(&state, START, "").await.status(), StatusCode::OK);
    error(
        post(&state, START, "").await,
        StatusCode::TOO_MANY_REQUESTS,
        "Too many CLI login attempts. Try again later.",
    )
    .await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 1);
}

#[rstest]
#[case::socket(false, "192.0.2.1")]
#[case::entire_forwarded(true, "1.2.3.4, 5.6.7.8")]
fn hashed_ip(#[case] trust: bool, #[case] expected: &str) {
    let mut request = Request::post(START)
        .header("x-forwarded-for", "1.2.3.4, 5.6.7.8")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 8080))));
    assert_eq!(
        rate_key(&request, trust),
        format!(
            "cli_sso_session:flow:start_rate_limit:{}",
            hash_token(expected)
        )
    );
}

#[rstest]
#[case::legacy(
    "sk-legacy",
    "Your litellm CLI is out of date and uses a login flow this proxy no longer supports. Upgrade it with `pip install -U 'litellm[proxy]'` and run `lite login` again."
)]
#[case::short("cli-12345678901", "Invalid CLI login session id")]
#[case::punctuation("cli-12345678901.", "Invalid CLI login session id")]
#[case::prefix("CLI-123456789012", "Invalid CLI login session id")]
#[tokio::test]
async fn rejects_id_before_cache(#[case] id: &str, #[case] detail: &str) {
    let state = login(&Arc::new(Fake::default()));
    let response = post(&state, &format!("/sso/cli/complete/{id}"), "").await;
    error(response, StatusCode::BAD_REQUEST, detail).await;
}

#[test]
fn login_id_lengths() {
    assert!(super::valid_id(&format!("cli-{}", "z".repeat(124))));
    assert!(!super::valid_id(&format!("cli-{}", "z".repeat(125))));
}

#[rstest]
#[case::missing(None)]
#[case::malformed(Some("{"))]
#[case::array(Some("[]"))]
#[case::no_poll(Some("{}"))]
#[tokio::test]
async fn expired(#[case] value: Option<&str>) {
    let cache = Arc::new(Fake::default());
    *cache.value.lock().unwrap() = value.map(str::to_owned);
    let response = post(&login(&cache), COMPLETE, "").await;
    error(response, StatusCode::BAD_REQUEST, EXPIRED).await;
}

#[rstest]
#[case::invalid("invalid", "Invalid CLI login session id")]
#[case::expired(ID, EXPIRED)]
#[tokio::test]
async fn cli_before_password_form(#[case] id: &str, #[case] detail: &str) {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let request = Request::get(format!(
        "https://proxy.example/sso/key/generate?source=litellm-cli&key={id}"
    ))
    .body(Body::empty())
    .unwrap();
    let response = public.oneshot(request).await.unwrap();
    error(response, StatusCode::BAD_REQUEST, detail).await;
}

#[tokio::test]
async fn public_completion_reaches_the_handler() {
    let app = setup(true).await;
    let public = public_routes(&app.services).unwrap();
    let request = Request::post(format!("https://proxy.example{COMPLETE}"))
        .body(Body::from(FORM))
        .unwrap();
    error(
        public.oneshot(request).await.unwrap(),
        StatusCode::BAD_REQUEST,
        EXPIRED,
    )
    .await;
}

#[rstest]
#[case::pending(r#"{"poll_secret_hash":"x","session_data":{"user_id":"a"}}"#)]
#[case::no_data(r#"{"poll_secret_hash":"x","sso_complete":true}"#)]
#[case::empty_data(r#"{"poll_secret_hash":"x","sso_complete":true,"session_data":{}}"#)]
#[tokio::test]
async fn not_ready(#[case] value: &str) {
    let cache = Arc::new(Fake::default());
    *cache.value.lock().unwrap() = Some(value.to_owned());
    error(
        post(&login(&cache), COMPLETE, FORM).await,
        StatusCode::BAD_REQUEST,
        "CLI login is not ready",
    )
    .await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 0);
}

fn ready() -> Flow {
    let json = format!(
        r#"{{"poll_secret_hash":"poll","user_code_hash":"{}","browser_complete_token_hash":"{}","sso_complete":true,"session_data":{{"user_id":"user","models":["a"],"teams":[]}},"extra":"kept"}}"#,
        hash_token("ABCD2345"),
        hash_token("browser+1")
    );
    decode_cli_flow(json.as_bytes()).unwrap()
}

#[rstest]
#[case::code("user_code=ABCD-2344&browser_complete_token=browser%2B1")]
#[case::token("user_code=ABCD-2345&browser_complete_token=browser1")]
#[case::absent("")]
#[case::first_duplicate("user_code=wrong&user_code=ABCD2345&browser_complete_token=browser%2B1")]
#[case::first_token(
    "user_code=ABCD2345&browser_complete_token=bad&browser_complete_token=browser%2B1"
)]
#[tokio::test]
async fn same_failure(#[case] body: &'static str) {
    let cache = Arc::new(Fake::default());
    *cache.value.lock().unwrap() = Some(serde_json::to_string(&ready()).unwrap());
    error(
        post(&login(&cache), COMPLETE, body).await,
        StatusCode::BAD_REQUEST,
        "Invalid verification code",
    )
    .await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn confirm_changes_only_flag() {
    let local = Arc::new(Fake::default());
    let remote = Arc::new(Fake::default());
    let mut before = ready();
    *remote.value.lock().unwrap() = Some(serde_json::to_string(&before).unwrap());
    let mut state = login(&local);
    state.stores.redis = Some(Arc::<Fake>::clone(&remote));
    let response = post(&state, COMPLETE, FORM).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    assert_eq!(text(response).await, SUCCESS_PAGE);
    before.user_code_verified = true;
    let saved = remote.value.lock().unwrap().clone().unwrap();
    assert_eq!(saved, serde_json::to_string(&before).unwrap());
    assert!(saved.contains("kept"));
    assert_eq!(local.writes.load(Ordering::Relaxed), 0);
    assert_eq!(post(&state, COMPLETE, FORM).await.status(), StatusCode::OK);
    assert_eq!(remote.writes.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn no_redis_fallback() {
    let cache = Arc::new(Fake::default());
    *cache.value.lock().unwrap() = Some(serde_json::to_string(&ready()).unwrap());
    let mut state = login(&cache);
    let remote = Fake {
        open: true,
        count: AtomicU32::new(0),
        value: Mutex::new(None),
        writes: AtomicU32::new(0),
        write_failure: false,
    };
    state.stores.redis = Some(Arc::new(remote));
    let response = post(&state, COMPLETE, FORM).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(text(response).await.contains("not found or expired"));
    assert_eq!(
        post(&state, START, "").await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(cache.writes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn failed_redis_write_is_a_server_error() {
    let remote = Arc::new(Fake {
        count: AtomicU32::new(0),
        value: Mutex::new(None),
        writes: AtomicU32::new(0),
        open: false,
        write_failure: true,
    });
    *remote.value.lock().unwrap() = Some(serde_json::to_string(&ready()).unwrap());
    let mut state = login(&Arc::new(Fake::default()));
    state.stores.redis = Some(Arc::<Fake>::clone(&remote));
    let response = post(&state, COMPLETE, FORM).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!text(response).await.is_empty());
    assert_eq!(remote.writes.load(Ordering::Relaxed), 0);
}

#[test]
fn cached_number_marker() {
    let number = CachedValue::Object(BTreeMap::from([(
        "$serde_json::private::Number".to_owned(),
        CachedValue::Text("1.5".to_owned()),
    )]));
    assert_eq!(serde_json::to_string(&cached_json(number)).unwrap(), "1.5");
    let sibling = CachedValue::Object(BTreeMap::from([
        (
            "$serde_json::private::Number".to_owned(),
            CachedValue::Text("1.5".to_owned()),
        ),
        ("user".to_owned(), CachedValue::Text("a".to_owned())),
    ]));
    assert_eq!(
        serde_json::to_string(&cached_json(sibling)).unwrap(),
        r#"{"$serde_json::private::Number":"1.5","user":"a"}"#
    );
}

#[tokio::test]
async fn local_refresh_and_window() {
    let clock = Arc::new(AtomicU32::new(0));
    let time = Arc::clone(&clock);
    let local = Local::new(Arc::new(move || f64::from(time.load(Ordering::Relaxed)))).unwrap();
    let mut state = login(&Arc::new(Fake::default()));
    state.stores.local = Some(Arc::new(local));
    let memory = state.stores.local.as_ref().unwrap();
    state.stores.save(ID, &ready()).await.unwrap();
    let key = "counter";
    assert_eq!(memory.increment(key, 60).await.unwrap(), 1);
    clock.store(59, Ordering::Relaxed);
    assert_eq!(memory.increment(key, 60).await.unwrap(), 2);
    clock.store(61, Ordering::Relaxed);
    assert_eq!(memory.increment(key, 60).await.unwrap(), 1);
    clock.store(599, Ordering::Relaxed);
    assert_eq!(post(&state, COMPLETE, FORM).await.status(), StatusCode::OK);
    clock.store(1198, Ordering::Relaxed);
    assert!(state.stores.load(ID).await.unwrap().user_code_verified);
    clock.store(1200, Ordering::Relaxed);
    assert!(matches!(state.stores.load(ID).await, Err(Error::Expired)));
}

#[test]
fn unicode_form() {
    let body = "user_code=&user_code=\u{df}_\u{968}!\u{5d0}\u{5b0}&user_code=no&browser_complete_token=%2B&browser_complete_token=no";
    let form = decode_cli_complete_form(body.as_bytes()).unwrap();
    assert_eq!(form.code_hash, hash_token("SS\u{968}\u{5d0}"));
    assert_eq!(form.browser_hash, hash_token("+"));
    assert!(decode_cli_complete_form(&[255]).is_err());
}

#[rstest]
#[case::valid("AHJZ-2349", ":AHJZ-2349")]
#[case::lowercase("ahjz-2349", "")]
#[case::confusable("AIOZ-2349", "")]
#[case::zero("ABCD-0123", "")]
#[case::punctuation("ABCD_2345", "")]
#[case::trailing("ABCD-2345\n", "")]
#[case::wrong_split("ABC-D2345", "")]
fn strict_prefill(#[case] code: &str, #[case] suffix: &str) {
    let state = cli_state(Some("litellm-cli"), Some(ID), Some(code));
    assert_eq!(
        state.unwrap(),
        format!("litellm-session-token:{ID}{suffix}")
    );
}

#[test]
fn no_state_without_cli_key() {
    assert_eq!(cli_state(None, Some(ID), None), None);
    assert_eq!(cli_state(Some("other"), Some(ID), None), None);
    assert_eq!(cli_state(Some("litellm-cli"), None, None), None);
    assert_eq!(cli_state(Some("litellm-cli"), Some(""), None), None);
}

#[rstest]
fn replays_the_cli_login_input_corpus(#[files("fuzz/corpus/cli_login_input/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_cli_flow(&bytes));
    drop(decode_cli_complete_form(&bytes));
}

#[tokio::test]
async fn non_utf8_is_bad_request() {
    let cache = Arc::new(Fake::default());
    *cache.value.lock().unwrap() = Some(serde_json::to_string(&ready()).unwrap());
    let request = Request::post(COMPLETE)
        .body(Body::from(vec![255_u8]))
        .unwrap();
    let response = routes(login(&cache)).oneshot(request).await.unwrap();
    error(
        response,
        StatusCode::BAD_REQUEST,
        "CLI login form is not UTF-8",
    )
    .await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 0);
}

#[test]
fn quoted_flow() {
    let value = serde_json::to_vec(&serde_json::to_string(&ready()).unwrap()).unwrap();
    let decoded = decode_cli_flow(&value).unwrap();
    assert_eq!(decoded.poll_secret_hash, "poll");
    assert!(decoded.sso_complete);
}

#[rstest]
#[case::missing_code(true)]
#[case::missing_browser(false)]
#[tokio::test]
async fn requires_both_hashes(#[case] remove_code: bool) {
    let cache = Arc::new(Fake::default());
    let mut flow = ready();
    if remove_code {
        flow.user_code_hash = None;
    } else {
        flow.browser_complete_token_hash = None;
    }
    *cache.value.lock().unwrap() = Some(serde_json::to_string(&flow).unwrap());
    error(
        post(&login(&cache), COMPLETE, FORM).await,
        StatusCode::BAD_REQUEST,
        "Invalid verification code",
    )
    .await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 0);
}
