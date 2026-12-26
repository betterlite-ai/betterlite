#![cfg(test)]

mod backend;

use super::diagnostic::CaptureDiagnostic;
use super::error::SsoDebugError;
use super::projection::Claims;
use super::{DebugFlow, State, debug_routes, routes};
use crate::generic_sso_callback::exchange::CallbackGuardError;
use crate::generic_sso_callback::failure::GenericSsoError;
use crate::google_sso::GoogleSsoError;
use crate::microsoft_login::error::MicrosoftLoginError;
use crate::sso_login_entry::oauth::LoginProvider;
use crate::sso_login_entry::response;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_server_base::auth_context::master_key_context;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt as _;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    claims: Option<BTreeMap<String, JsonValue>>,
    fails: bool,
}

#[async_trait]
impl DebugFlow for Fake {
    async fn authorize(
        &self,
        _request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Response {
        self.calls
            .lock()
            .unwrap()
            .push(format!("login {provider:?} {redirect}"));
        response::redirect("https://idp.test/authorize", &["sso_state=test".to_owned()])
    }
    async fn callback(
        &self,
        _request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Result<Option<Claims>, SsoDebugError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("callback {provider:?} {redirect}"));
        if self.fails {
            return Err(SsoDebugError::Google(GoogleSsoError::MissingClientSecret));
        }
        Ok(self.claims.clone().map(|fields| Claims {
            parsed_by_proxy: fields.clone(),
            raw_claims: fields.clone(),
            access_token_claims: fields,
        }))
    }
}

#[async_trait]
impl CaptureDiagnostic for Fake {
    async fn check(&self) {
        self.calls.lock().unwrap().push("diagnostic".to_owned());
    }
}

fn state(env: &[(&str, &str)], fake: &Arc<Fake>) -> State {
    let lookup = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let flow = Arc::clone(fake);
    let diagnostic = Arc::clone(fake);
    State {
        config: Arc::new(ConfigLoader { lookup }.load("{}").unwrap()),
        flow,
        diagnostic,
        row_count: Arc::new(|| 0),
    }
}

async fn get(state: State, path: &str, authenticated: bool) -> Response {
    let mut request = Request::builder()
        .uri(format!("https://proxy.test{path}"))
        .body(Body::empty())
        .unwrap();
    if authenticated {
        let key = SecretString::from("master");
        request
            .extensions_mut()
            .insert(master_key_context(Some(&key), &key).unwrap().unwrap());
    }
    let both = routes(state.clone()).merge(debug_routes(state));
    both.oneshot(request).await.unwrap()
}

async fn body(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[rstest]
#[case::settings("/sso/get/ui_settings", 401)]
#[case::readiness("/sso/readiness", 401)]
#[case::login("/sso/debug/login", 404)]
#[case::callback("/sso/debug/callback", 404)]
#[tokio::test]
async fn gates_routes(#[case] path: &str, #[case] status: u16) {
    let fake = Arc::new(Fake::default());
    let result = get(state(&[], &fake), path, false).await;
    assert_eq!(result.status().as_u16(), status);
    assert_eq!(result.headers()[header::CONTENT_TYPE], "application/json");
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::google(&[("GOOGLE_CLIENT_ID", "g"), ("MICROSOFT_CLIENT_ID", "m")], "google", &["GOOGLE_CLIENT_SECRET"])]
#[case::microsoft(&[("MICROSOFT_CLIENT_ID", "m"), ("GENERIC_CLIENT_ID", "o")], "microsoft", &["MICROSOFT_CLIENT_SECRET", "MICROSOFT_TENANT"])]
#[case::generic(&[("GENERIC_CLIENT_ID", "o")], "generic", &["GENERIC_CLIENT_SECRET", "GENERIC_AUTHORIZATION_ENDPOINT", "GENERIC_TOKEN_ENDPOINT", "GENERIC_USERINFO_ENDPOINT"])]
#[tokio::test]
async fn readiness_reports_ordered_missing(
    #[case] env: &[(&str, &str)],
    #[case] provider: &str,
    #[case] missing: &[&str],
) {
    let response = get(
        state(env, &Arc::new(Fake::default())),
        "/sso/readiness",
        true,
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let text = body(response).await;
    assert!(text.contains(&format!("\"provider\":\"{provider}\"")));
    assert!(text.contains(&serde_json::to_string(missing).unwrap()));
    assert!(text.contains("\"status\":\"unhealthy\",\"sso_configured\":true"));
}

#[rstest]
#[case::google(&[("GOOGLE_CLIENT_ID", ""), ("MICROSOFT_CLIENT_ID", "m"), ("GENERIC_CLIENT_ID", "o")], Some(LoginProvider::Google))]
#[case::microsoft(&[("MICROSOFT_CLIENT_ID", ""), ("GENERIC_CLIENT_ID", "o")], Some(LoginProvider::Microsoft))]
#[case::generic(&[("GENERIC_CLIENT_ID", "")], Some(LoginProvider::Generic))]
#[case::saml(&[("SAML_IDP_METADATA_XML", "<xml/>")], None)]
#[case::absent(&[], None)]
fn shares_login_provider_selection(
    #[case] env: &[(&str, &str)],
    #[case] expected: Option<LoginProvider>,
) {
    use super::status::provider;
    use crate::sso_login_entry::oauth::select_provider;
    use betterlite_config::sso_identity_bridge::load_bridge_settings;
    let lookup = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let login_settings = load_bridge_settings(&lookup);
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    assert_eq!(select_provider(&login_settings), expected);
    assert_eq!(provider(&config), expected);
}

#[tokio::test]
async fn saml_ui_and_readiness_disagree() {
    let fake = Arc::new(Fake::default());
    let setup = state(&[("SAML_IDP_METADATA_XML", "<xml/>")], &fake);
    let ui = body(get(setup.clone(), "/sso/get/ui_settings", true).await).await;
    assert_eq!(
        ui,
        r#"{"PROXY_BASE_URL":null,"PROXY_LOGOUT_URL":null,"LITELLM_UI_API_DOC_BASE_URL":null,"DEFAULT_TEAM_DISABLED":false,"SSO_ENABLED":true,"NUM_SPEND_LOGS_ROWS":0,"DISABLE_EXPENSIVE_DB_QUERIES":false}"#
    );
    let ready = body(get(setup, "/sso/readiness", true).await).await;
    assert_eq!(
        ready,
        r#"{"status":"healthy","sso_configured":false,"message":"No SSO provider configured"}"#
    );
}

#[rstest]
#[case::below(999_999, false)]
#[case::equal(1_000_000, false)]
#[case::above(1_000_001, true)]
#[tokio::test]
async fn spend_threshold(#[case] count: i64, #[case] disabled: bool) {
    let mut setup = state(&[], &Arc::new(Fake::default()));
    setup.row_count = Arc::new(move || count);
    let text = body(get(setup, "/sso/get/ui_settings", true).await).await;
    assert!(text.contains(&format!("\"NUM_SPEND_LOGS_ROWS\":{count}")));
    assert!(text.contains(&format!("\"DISABLE_EXPENSIVE_DB_QUERIES\":{disabled}")));
}

#[tokio::test]
async fn debug_callback_scrubs_and_escapes() {
    let fields = serde_json::from_str::<BTreeMap<String, JsonValue>>(r#"{"access_token":"secret-a","id_token":"secret-i","refresh_token":"secret-r","_private":1,"absent":null,"enabled":false,"zero":0,"name":"</script><img src=x>","groups":["a",true,null]}"#).unwrap();
    let fake = Arc::new(Fake {
        calls: Mutex::new(Vec::new()),
        claims: Some(fields),
        fails: false,
    });
    let setup = state(
        &[
            ("ENABLE_SSO_DEBUG", "true"),
            ("GOOGLE_CLIENT_ID", "g"),
            ("PROXY_BASE_URL", "https://public.test/base/"),
        ],
        &fake,
    );
    let response = get(setup, "/sso/debug/callback?state=x", false).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_safe_html(&body(response).await);
    assert_eq!(
        *fake.calls.lock().unwrap(),
        [
            "callback Google https://public.test/base/sso/debug/callback",
            "diagnostic"
        ]
    );
}

#[tokio::test]
async fn debug_no_provider_and_empty_result() {
    let fake = Arc::new(Fake::default());
    let setup = state(&[("ENABLE_SSO_DEBUG", "true")], &fake);
    assert_eq!(
        body(get(setup.clone(), "/sso/debug/login", false).await).await,
        "null"
    );
    let response = get(setup, "/sso/debug/callback", false).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(body(response).await.contains("No data"));
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::google("GOOGLE_CLIENT_ID", "Google")]
#[case::microsoft("MICROSOFT_CLIENT_ID", "Microsoft")]
#[case::generic("GENERIC_CLIENT_ID", "Generic")]
#[tokio::test]
async fn debug_dispatch(#[case] variable: &str, #[case] provider: &str) {
    let fake = Arc::new(Fake::default());
    let setup = state(&[("ENABLE_SSO_DEBUG", "true"), (variable, "id")], &fake);
    let login = get(setup.clone(), "/sso/debug/login", false).await;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        login.headers()[header::LOCATION],
        "https://idp.test/authorize"
    );
    let callback = get(setup, "/sso/debug/callback", false).await;
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        *fake.calls.lock().unwrap(),
        [
            format!("login {provider} https://proxy.test/sso/debug/callback"),
            format!("callback {provider} https://proxy.test/sso/debug/callback")
        ]
    );
}

#[rstest]
#[case::google(&[("GOOGLE_CLIENT_ID", "id"), ("GOOGLE_CLIENT_SECRET", "secret")], "Google", "google")]
#[case::microsoft(&[("MICROSOFT_CLIENT_ID", "id"), ("MICROSOFT_CLIENT_SECRET", "secret"), ("MICROSOFT_TENANT", "tenant")], "Microsoft", "microsoft")]
#[case::generic(&[("GENERIC_CLIENT_ID", "id"), ("GENERIC_CLIENT_SECRET", "secret"), ("GENERIC_AUTHORIZATION_ENDPOINT", "a"), ("GENERIC_TOKEN_ENDPOINT", "t"), ("GENERIC_USERINFO_ENDPOINT", "u")], "Generic", "generic")]
#[tokio::test]
async fn readiness_complete(#[case] env: &[(&str, &str)], #[case] title: &str, #[case] name: &str) {
    let result = get(
        state(env, &Arc::new(Fake::default())),
        "/sso/readiness",
        true,
    )
    .await;
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(
        body(result).await,
        format!(
            r#"{{"status":"healthy","sso_configured":true,"provider":"{name}","message":"{title} SSO is properly configured"}}"#
        )
    );
}

#[tokio::test]
async fn callback_ignores_root_path() {
    use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
    let fake = Arc::new(Fake::default());
    let setup = state(
        &[
            ("ENABLE_SSO_DEBUG", "true"),
            ("GOOGLE_CLIENT_ID", "id"),
            ("PROXY_BASE_URL", "https://public.test"),
        ],
        &fake,
    );
    let mut request = Request::builder()
        .uri("https://proxy.test/sso/debug/callback")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(RequestRootPath("/root".to_owned()));
    let response = debug_routes(setup).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["callback Google https://public.test/sso/debug/callback"]
    );
}

#[test]
fn projection_filters_nested_tokens() {
    let fields = serde_json::from_str::<BTreeMap<String, JsonValue>>(r#"{"_private":1,"absent":null,"extra":{"id_token":"nested-secret","ok":true},"list":[{"refresh_token":"nested-secret"}]}"#).unwrap();
    let html = super::projection::render(Claims {
        parsed_by_proxy: fields,
        raw_claims: BTreeMap::new(),
        access_token_claims: BTreeMap::new(),
    })
    .unwrap();
    assert!(!html.contains("nested-secret"));
    assert!(!html.contains("_private"));
    assert!(!html.contains("absent"));
    assert!(html.contains("{'ok': True}"));
    assert!(html.contains("[{}]"));
}

#[tokio::test]
async fn diagnostic_failure_is_nonblocking() {
    use super::diagnostic::Capture;
    use crate::sso_identity_bridge::warnings::RetentionCheck;
    use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
    use std::future::{Future, ready};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Retention(Arc<AtomicUsize>);
    impl RetentionCheck for Retention {
        type Error = io::Error;
        fn retention_enabled(&self) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            self.0.fetch_add(1, Ordering::SeqCst);
            ready(Err(io::Error::other("offline")))
        }
    }
    let called = Arc::new(AtomicUsize::new(0));
    let providers = SsoIdentityBridgeSettings {
        google_client_id: Some("google".to_owned()),
        microsoft_client_id: None,
        generic_client_id: None,
        saml_idp_metadata_url: None,
        saml_idp_metadata_xml: None,
    };
    Capture {
        providers,
        retention: Retention(Arc::clone(&called)),
    }
    .check()
    .await;
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::google(
    SsoDebugError::Google(GoogleSsoError::MissingClientSecret),
    500,
    "GOOGLE_CLIENT_SECRET"
)]
#[case::microsoft(
    SsoDebugError::Microsoft(MicrosoftLoginError::MissingTenant),
    500,
    "MICROSOFT_TENANT"
)]
#[case::generic(
    SsoDebugError::Generic(GenericSsoError::Guard(CallbackGuardError::State)),
    400,
    "state"
)]
#[tokio::test]
async fn error_contract(#[case] error: SsoDebugError, #[case] status: u16, #[case] param: &str) {
    use axum::response::IntoResponse as _;
    let response = error.into_response();
    assert_eq!(response.status().as_u16(), status);
    let text = body(response).await;
    assert!(text.contains(&format!("\"param\":\"{param}\"")));
    assert!(text.contains("\"type\":\"auth_error\""));
    assert!(text.contains(&format!("\"code\":\"{status}\"")));
}

fn assert_safe_html(html: &str) {
    assert!(!html.contains("secret-"));
    assert!(!html.contains("</script><img"));
    assert!(html.contains("\\u003c/script\\u003e"));
    assert!(html.contains("['a', True, None]"));
    assert!(html.contains("\"enabled\": false"));
    assert!(html.contains("\"zero\": 0"));
}

#[rstest]
#[case::request_base(
    None,
    "/sso/debug/callback",
    "https://proxy.test/root/sso/debug/callback"
)]
#[case::configured_login(
    Some("https://public.test"),
    "/sso/debug/login",
    "https://public.test/root/sso/debug/callback"
)]
#[tokio::test]
async fn root_path_url_contract(
    #[case] proxy: Option<&str>,
    #[case] path: &str,
    #[case] expected: &str,
) {
    use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
    let fake = Arc::new(Fake::default());
    let mut env = vec![("ENABLE_SSO_DEBUG", "true"), ("GOOGLE_CLIENT_ID", "id")];
    if let Some(base) = proxy {
        env.push(("PROXY_BASE_URL", base));
    }
    let mut request = Request::builder()
        .uri(format!("https://proxy.test{path}"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(RequestRootPath("/root".to_owned()));
    let _response = debug_routes(state(&env, &fake))
        .oneshot(request)
        .await
        .unwrap();
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .ends_with(expected)
    );
}

#[tokio::test]
async fn callback_error_preserves_contract() {
    let fake = Arc::new(Fake {
        calls: Mutex::new(Vec::new()),
        claims: None,
        fails: true,
    });
    let setup = state(
        &[("ENABLE_SSO_DEBUG", "true"), ("GOOGLE_CLIENT_ID", "id")],
        &fake,
    );
    let result = get(setup, "/sso/debug/callback", false).await;
    assert_eq!(result.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body(result)
            .await
            .contains("\"param\":\"GOOGLE_CLIENT_SECRET\"")
    );
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::login("/sso/debug/login", "false")]
#[case::callback("/sso/debug/callback", "false")]
#[case::false_alias("/sso/debug/login", "off")]
#[tokio::test]
async fn auth_does_not_bypass_opt_in(#[case] path: &str, #[case] flag: &str) {
    let fake = Arc::new(Fake::default());
    let result = get(
        state(
            &[("ENABLE_SSO_DEBUG", flag), ("GOOGLE_CLIENT_ID", "id")],
            &fake,
        ),
        path,
        true,
    )
    .await;
    assert_eq!(result.status(), StatusCode::NOT_FOUND);
    assert_eq!(body(result).await, r#"{"detail":"Not Found"}"#);
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn configured_ui_values_and_live_count() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let fake = Arc::new(Fake::default());
    let mut setup = state(
        &[
            ("PROXY_BASE_URL", "https://base.test"),
            ("PROXY_LOGOUT_URL", "https://logout.test"),
            ("LITELLM_UI_API_DOC_BASE_URL", "https://docs.test"),
            ("PROXY_DEFAULT_TEAM_DISABLED", "true"),
            ("MAX_SPENDLOG_ROWS_TO_QUERY", "0"),
        ],
        &fake,
    );
    let rows = Arc::new(AtomicI64::new(0));
    let reader = Arc::clone(&rows);
    setup.row_count = Arc::new(move || reader.load(Ordering::SeqCst));
    let first = body(get(setup.clone(), "/sso/get/ui_settings", true).await).await;
    assert_eq!(
        first,
        r#"{"PROXY_BASE_URL":"https://base.test","PROXY_LOGOUT_URL":"https://logout.test","LITELLM_UI_API_DOC_BASE_URL":"https://docs.test","DEFAULT_TEAM_DISABLED":true,"SSO_ENABLED":false,"NUM_SPEND_LOGS_ROWS":0,"DISABLE_EXPENSIVE_DB_QUERIES":false}"#
    );
    rows.store(1, Ordering::SeqCst);
    let second = body(get(setup, "/sso/get/ui_settings", true).await).await;
    assert!(second.contains("\"NUM_SPEND_LOGS_ROWS\":1"));
    assert!(second.contains("\"DISABLE_EXPENSIVE_DB_QUERIES\":true"));
}
