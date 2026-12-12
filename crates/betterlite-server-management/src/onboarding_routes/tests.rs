#![cfg(test)]

mod corpus;
mod postgres;

use betterlite_config::ui_theme::UIThemeEnvironment;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fs;
use std::future::ready;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tempfile::{NamedTempFile, tempdir};
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::sso_types::identity::{LoginMethod, ReturnedUiTokenObject};
use betterlite_config::sections::Sections;
use betterlite_config::sections::key_access::PersonalKeyGeneration;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tower::ServiceExt as _;

use super::assets::Assets;
use super::error::OnboardingError;
use super::store::Accounts;
use super::{Backend, Onboarding, routes};
use crate::password_login::error::LoginError;
use crate::password_login::ports::SessionRequest;
use crate::password_policy::error::PasswordError;
use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::ports::{BreachScreening, UiSessionRows};
use crate::ui_sessions::revoke::Revocation;
use crate::user_invitation::InvitationRecord;
use crate::user_update::error::UserUpdateError;

const MASTER: &str = "0123456789abcdef0123456789abcdef";
const GET: &str = "/onboarding/get_token?invite_link=invite";
const USED: &str = "Invitation link has already been used.";
const MISSING: &str = "User does not exist in db.";
const PASSWORD: &str = "PassWord!123456";

fn now() -> DateTime<Utc> {
    "2026-03-04T12:00:00Z".parse().unwrap()
}

enum Failure {
    None,
    Breach,
    NoUser,
    Race,
    Http,
    Object,
    Rollback,
}

struct Memory {
    link: Option<InvitationRecord>,
    failure: Failure,
    calls: Mutex<Vec<&'static str>>,
    hash: Mutex<Option<String>>,
}

impl Memory {
    fn new(failure: Failure) -> Self {
        Self {
            link: Some(InvitationRecord {
                id: "invite".to_owned(),
                user_id: "alice".to_owned(),
                is_accepted: false,
                accepted_at: None,
                expires_at: "2026-03-04T00:00:00Z".parse().unwrap(),
                created_at: now(),
                created_by: "admin".to_owned(),
                updated_at: now(),
                updated_by: "admin".to_owned(),
            }),
            failure,
            calls: Mutex::default(),
            hash: Mutex::default(),
        }
    }
}

impl Backend for Memory {
    fn invitation(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<InvitationRecord>, OnboardingError>> + Send {
        assert_eq!(id, "invite");
        ready(Ok(self.link.clone()))
    }

    fn writer(&self) -> &impl Accounts {
        self
    }

    fn revocation(&self) -> Revocation<'_> {
        Revocation {
            sessions: Some(self),
            archive: None,
            eviction: None,
        }
    }

    fn mint(
        &self,
        request: &SessionRequest,
    ) -> impl Future<Output = Result<SecretString, LoginError>> + Send {
        self.calls.lock().unwrap().push("mint");
        assert_eq!(request.team_id, UI_TEAM_ID);
        assert_eq!(request.duration, "18h");
        assert_eq!(request.key_max_budget, Some(Decimal::TEN));
        assert_eq!(request.user_role.as_deref(), Some("internal_user"));
        assert_eq!(request.user_id, "alice");
        assert!(request.models.is_empty());
        assert!(request.aliases.is_empty());
        assert!(request.config.is_empty());
        assert_eq!(request.spend, Decimal::ZERO);
        assert!(request.metadata.is_none());
        assert!(request.allowed_routes.is_none());
        ready(match self.failure {
            Failure::Http => Err(LoginError::from(UserUpdateError::http(409, "conflict"))),
            Failure::Object => Err(LoginError::from(UserUpdateError::http_error(
                429,
                "slow down",
            ))),
            Failure::Rollback => Err(LoginError::from(UserUpdateError::Plain(
                "internal".to_owned(),
            ))),
            Failure::None | Failure::Race | Failure::Breach | Failure::NoUser => {
                Ok(SecretString::from("new-key"))
            }
        })
    }
}

impl Accounts for Memory {
    fn user(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<LiteLLMUserTable, OnboardingError>> + Send {
        assert_eq!(id, "alice");
        if matches!(self.failure, Failure::NoUser) {
            return ready(Err(OnboardingError::NoUser));
        }
        ready(Ok(serde_json::from_str(r#"{"user_id":"alice","user_email":"a+b@example.org","user_role":"internal_user","user_alias":"Ali","password":"hidden","password_reset_required":false}"#).unwrap()))
    }

    async fn accept(
        &self,
        link: &InvitationRecord,
        hash: &str,
        clock: fn() -> DateTime<Utc>,
    ) -> Result<LiteLLMUserTable, OnboardingError> {
        assert_eq!(link.id, "invite");
        assert_eq!(clock(), now());
        if matches!(self.failure, Failure::Race) {
            return Err(OnboardingError::Used);
        }
        let user = self.user(&link.user_id).await?;
        *self.hash.lock().unwrap() = Some(hash.to_owned());
        self.calls.lock().unwrap().push("commit");
        Ok(user)
    }

    fn release(
        &self,
        link: &InvitationRecord,
        at: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), OnboardingError>> + Send {
        assert_eq!(at, now());
        assert_eq!(link.user_id, "alice");
        self.calls.lock().unwrap().push("release");
        if matches!(self.failure, Failure::Rollback) {
            return ready(Err(OnboardingError::NoDatabase));
        }
        ready(Ok(()))
    }
}

#[async_trait]
impl UiSessionRows for Memory {
    async fn sessions_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
        assert_eq!(user_id, "alice");
        self.calls.lock().unwrap().push("revoke");
        Ok(Vec::new())
    }

    async fn find_session(
        &self,
        _: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        panic!("no session should be kept")
    }

    async fn delete_sessions(&self, _: &[String]) -> Result<(), UiSessionError> {
        panic!("no sessions in fixture")
    }
}

#[async_trait]
impl BreachScreening for Memory {
    async fn validate_password_not_breached(
        &self,
        password: &SecretString,
    ) -> Result<(), PasswordError> {
        assert_eq!(password.expose_secret(), PASSWORD);
        self.calls.lock().unwrap().push("screen");
        if matches!(self.failure, Failure::Breach) {
            return Err(PasswordError::Breached);
        }
        Ok(())
    }
}

type TestState = Onboarding<Memory, Memory>;

fn setup(memory: Memory) -> (TestState, Arc<Memory>) {
    let mut sections = Sections::default();
    sections.ui_session_token.duration = "18h".to_owned();
    sections.password_login.budget = Some(Decimal::TEN);
    sections.request_root_paths.server_root_path = "/proxy".to_owned();
    sections.key_access.key_generation.configured = true;
    sections.key_access.key_generation.personal = Some(PersonalKeyGeneration {
        allowed_user_roles: Some(vec!["proxy_admin".to_owned()]),
        required_params: None,
    });
    let shared = Arc::new(memory);
    let state = Onboarding {
        database: Some(Arc::clone(&shared)),
        master_key: Some(SecretString::from(MASTER)),
        sections: Arc::new(sections),
        premium_user: true,
        urls: CustomUrls::default(),
        clock: now,
        breach: Arc::clone(&shared),
        hashing: PasswordHasher::new(OsSalts, 1),
    };
    (state, shared)
}

fn assets_at(root: &Path) -> Assets {
    Assets {
        theme: UIThemeEnvironment::default(),
        home: Some(root.to_path_buf()),
        non_root: false,
        directory: None,
        bundled: root.to_path_buf(),
        dashboard: root.join("ui"),
    }
}

fn app(state: TestState) -> Router {
    routes(state, assets_at(Path::new("unused")))
}

async fn get(router: Router, path: &str) -> Response {
    let request = Request::get(path)
        .header(header::HOST, "gateway.test")
        .body(Body::empty())
        .unwrap();
    router.oneshot(request).await.unwrap()
}

fn claim(token: Option<&str>, user: &str, password: &str) -> Request<Body> {
    let mut builder =
        Request::post("/onboarding/claim_token").header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = token {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    let body =
        format!(r#"{{"invitation_link":"invite","user_id":"{user}","password":"{password}"}}"#);
    builder.body(Body::from(body)).unwrap()
}

async fn body<T>(response: Response, status: StatusCode) -> T
where
    T: DeserializeOwned,
{
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[derive(Deserialize)]
struct Detail<T> {
    detail: T,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

async fn failure(response: Response, status: StatusCode, expected: &str) {
    let result: Detail<ErrorBody> = body(response, status).await;
    assert_eq!(result.detail.error, expected);
}

#[derive(Deserialize)]
struct Proxy {
    error: BTreeMap<String, String>,
}

async fn proxy(response: Response, status: StatusCode, kind: &str, param: &str) -> String {
    let result: Proxy = body(response, status).await;
    assert_eq!(result.error["type"], kind);
    assert_eq!(result.error["code"], status.as_str());
    assert_eq!(result.error["param"], param);
    result.error["message"].clone()
}

#[tokio::test]
async fn master_and_database_order() {
    let (mut state, _) = setup(Memory::new(Failure::None));
    state.master_key = None;
    let router = app(state);
    let response = router
        .oneshot(claim(None, "alice", PASSWORD))
        .await
        .unwrap();
    let message = proxy(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "auth_error",
        "master_key",
    )
    .await;
    assert!(message.contains("Master Key not set for Proxy."));
    assert!(message.ends_with("use `--detailed_debug` to debug issue."));
    check_disconnected(&message).await;
}

async fn check_disconnected(message: &str) {
    let (mut missing, _) = setup(Memory::new(Failure::None));
    missing.database = None;
    missing.master_key = None;
    let both = app(missing);
    let read = get(both.clone(), GET).await;
    let also_missing = proxy(
        read,
        StatusCode::INTERNAL_SERVER_ERROR,
        "auth_error",
        "master_key",
    )
    .await;
    assert_eq!(message, also_missing);
    let write = both.oneshot(claim(None, "alice", PASSWORD)).await.unwrap();
    let db = CommonProxyErrors::DbNotConnectedError.as_str();
    failure(write, StatusCode::INTERNAL_SERVER_ERROR, db).await;
    let (mut available, _) = setup(Memory::new(Failure::None));
    available.database = None;
    let disconnected = get(app(available), GET).await;
    failure(disconnected, StatusCode::INTERNAL_SERVER_ERROR, db).await;
}

#[rstest]
#[case::absent("missing", "Invitation link does not exist in db.")]
#[case::expired("expired", "Invitation link has expired.")]
#[case::accepted("flag", USED)]
#[case::stamped("stamp", USED)]
#[tokio::test]
async fn both_check_invitation(#[case] condition: &str, #[case] message: &str) {
    let mut memory = Memory::new(Failure::None);
    let link = memory.link.as_mut().unwrap();
    match condition {
        "expired" => {
            link.expires_at = "2026-03-03T23:59:59Z".parse().unwrap();
            link.is_accepted = true;
        }
        "flag" => link.is_accepted = true,
        "stamp" => link.accepted_at = Some(now()),
        _ => memory.link = None,
    }
    let (state, shared) = setup(memory);
    let router = app(state);
    let read = get(router.clone(), GET).await;
    failure(read, StatusCode::UNAUTHORIZED, message).await;
    let response = router
        .oneshot(claim(None, "wrong", PASSWORD))
        .await
        .unwrap();
    failure(response, StatusCode::UNAUTHORIZED, message).await;
    assert!(shared.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wrong_user_precedes_header() {
    let (state, _) = setup(Memory::new(Failure::None));
    let router = app(state);
    let wrong = router
        .clone()
        .oneshot(claim(None, "eve", PASSWORD))
        .await
        .unwrap();
    failure(wrong, StatusCode::UNAUTHORIZED,"Invalid invitation link. The user id submitted does not match the user id this link is attached to. Got=eve, Expected=alice").await;
    let absent = router
        .oneshot(claim(None, "alice", PASSWORD))
        .await
        .unwrap();
    failure(
        absent,
        StatusCode::UNAUTHORIZED,
        "Missing onboarding session for invitation link.",
    )
    .await;
}

#[derive(Deserialize)]
struct Answer {
    login_url: String,
    token: SecretString,
    user_email: String,
    user: Option<LiteLLMUserTable>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Session {
    token_type: String,
    invitation_link: String,
    user_id: String,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nbf: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iat: Option<i64>,
}

fn signed(session: &Session, master: &str) -> String {
    encode(
        &Header::new(Algorithm::HS256),
        session,
        &EncodingKey::from_secret(master.as_bytes()),
    )
    .unwrap()
}

fn valid() -> Session {
    Session {
        token_type: "litellm_onboarding".to_owned(),
        invitation_link: "invite".to_owned(),
        user_id: "alice".to_owned(),
        exp: now().timestamp().checked_add(1).unwrap(),
        iat: Some(now().timestamp()),
        nbf: Some(now().timestamp()),
    }
}

fn verify<T>(token: &SecretString) -> T
where
    T: DeserializeOwned,
{
    let mut validation = Validation::new(Algorithm::HS256);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    decode(
        token.expose_secret(),
        &DecodingKey::from_secret(MASTER.as_bytes()),
        &validation,
    )
    .unwrap()
    .claims
}

fn verify_ui(answer: &Answer, auth: &str) -> SecretString {
    let token: ReturnedUiTokenObject = verify(&answer.token);
    let fields: BTreeMap<String, Box<RawValue>> = verify(&answer.token);
    assert_eq!(fields.len(), 10);
    assert!(!fields.contains_key("exp"));
    assert_eq!(token.user_id, "alice");
    assert_eq!(token.user_role, "internal_user");
    assert_eq!(token.user_email.as_deref(), Some("a+b@example.org"));
    assert_eq!(token.login_method, LoginMethod::UsernamePassword);
    assert!(token.premium_user.0);
    assert!(!token.password_reset_required.0);
    assert!(token.personal_key_creation_disabled.0);
    assert_eq!(token.auth_header_name, auth);
    assert_eq!(token.server_root_path, "/proxy");
    assert_eq!(answer.user_email, "a+b@example.org");
    token.key
}

async fn require_custom_header(router: Router, inner: &SecretString) {
    let ignored = router
        .oneshot(claim(Some(inner.expose_secret()), "alice", PASSWORD))
        .await
        .unwrap();
    failure(
        ignored,
        StatusCode::UNAUTHORIZED,
        "Missing onboarding session for invitation link.",
    )
    .await;
}

#[tokio::test]
async fn same_day_token_and_claim() {
    let (mut state, shared) = setup(Memory::new(Failure::None));
    Arc::make_mut(&mut state.sections)
        .password_login
        .auth_header = Some("X-Invite".to_owned());
    let router = app(state);
    let first: Answer = body(get(router.clone(), GET).await, StatusCode::OK).await;
    assert_eq!(
        first.login_url,
        format!(
            "http://gateway.test/proxy/ui/onboarding?token={}&user_email=a+b@example.org",
            first.token.expose_secret()
        )
    );
    assert!(first.user.is_none());
    let inner = verify_ui(&first, "X-Invite");
    let session: Session = verify(&inner);
    assert_eq!(session.token_type, "litellm_onboarding");
    assert_eq!(session.user_id, "alice");
    assert_eq!(session.invitation_link, "invite");
    assert_eq!(session.exp, now().timestamp().checked_add(900).unwrap());
    require_custom_header(router.clone(), &inner).await;
    let request = custom_claim(&inner);
    let result: Answer = body(router.oneshot(request).await.unwrap(), StatusCode::OK).await;
    assert_eq!(
        result.login_url,
        "http://gateway.test/other/ui?login=success"
    );
    assert_eq!(verify_ui(&result, "X-Invite").expose_secret(), "new-key");
    let user = result.user.unwrap();
    assert!(user.password.is_none());
    assert_eq!(user.user_alias.as_deref(), Some("Ali"));
    verify_password_change(&shared).await;
}

fn custom_claim(inner: &SecretString) -> Request<Body> {
    let mut request = claim(None, "alice", PASSWORD);
    request.headers_mut().insert(
        "x-invite",
        format!("bEaReR {}", inner.expose_secret()).parse().unwrap(),
    );
    request
        .extensions_mut()
        .insert(RequestRootPath("/other".to_owned()));
    request
        .headers_mut()
        .insert(header::HOST, "gateway.test".parse().unwrap());
    request
}

async fn verify_password_change(shared: &Memory) {
    assert_eq!(
        *shared.calls.lock().unwrap(),
        ["screen", "commit", "revoke", "mint"]
    );
    let stored = shared.hash.lock().unwrap().take().unwrap();
    assert!(
        PasswordHasher::new(OsSalts, 1)
            .verify(&SecretString::from(PASSWORD), &stored)
            .await
    );
}

#[rstest]
#[case::signature("signature")]
#[case::expired("expired")]
#[case::type_mismatch("type")]
#[case::link("link")]
#[case::user("user")]
#[case::format("format")]
#[case::scheme("scheme")]
#[case::timeless("timeless")]
#[case::not_yet("nbf")]
#[case::future("iat")]
#[tokio::test]
async fn rejects_invalid_sessions(#[case] fault: &str) {
    let (state, shared) = setup(Memory::new(Failure::None));
    let mut session = valid();
    match fault {
        "expired" => session.exp = now().timestamp(),
        "type" => session.token_type.clear(),
        "iat" => session.iat = Some(session.exp),
        "nbf" => session.nbf = Some(session.exp),
        "link" => session.invitation_link.clear(),
        "user" => session.user_id.clear(),
        _ => {}
    }
    let token = match fault {
        "signature" => signed(&session, "wrong key"),
        "format" => "Bearer invalid".to_owned(),
        "scheme" => format!("Basic {}", signed(&session, MASTER)),
        "timeless" => timeless(),
        _ => signed(&session, MASTER),
    };
    let reply = app(state)
        .oneshot(claim(Some(&token), "alice", PASSWORD))
        .await
        .unwrap();
    failure(
        reply,
        StatusCode::UNAUTHORIZED,
        "Invalid onboarding session for invitation link.",
    )
    .await;
    assert!(shared.calls.lock().unwrap().is_empty());
}

fn timeless() -> String {
    let claims = BTreeMap::from([
        ("token_type", "litellm_onboarding"),
        ("invitation_link", "invite"),
        ("user_id", "alice"),
    ]);
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(MASTER.as_bytes()),
    )
    .unwrap()
}

async fn submit(router: Router, password: &str) -> Response {
    let token = signed(&valid(), MASTER);
    router
        .oneshot(claim(Some(&token), "alice", password))
        .await
        .unwrap()
}

#[tokio::test]
async fn policy_before_screening() {
    let (mut state, shared) = setup(Memory::new(Failure::Breach));
    Arc::make_mut(&mut state.sections)
        .password_login
        .auth_header = None;
    state.urls.proxy_base_url = Some("https://custom.test///".to_owned());
    let router = app(state);
    let response: Answer = body(get(router.clone(), GET).await, StatusCode::OK).await;
    assert!(
        response
            .login_url
            .starts_with("https://custom.test/proxy/ui/onboarding?")
    );
    let inner = verify_ui(&response, "Authorization");
    assert!(!inner.expose_secret().is_empty());
    let weak = submit(router.clone(), "abc").await;
    let policy = proxy(
        weak,
        StatusCode::BAD_REQUEST,
        "validation_error",
        "password",
    )
    .await;
    assert!(policy.contains("policy"));
    let breached = submit(router, PASSWORD).await;
    let message = proxy(
        breached,
        StatusCode::BAD_REQUEST,
        "validation_error",
        "password",
    )
    .await;
    assert!(message.contains("breaches"));
    assert_eq!(*shared.calls.lock().unwrap(), ["screen"]);
}

#[rstest]
#[case::missing(Failure::NoUser, MISSING)]
#[case::concurrent(Failure::Race, USED)]
#[tokio::test]
async fn failed_claim_stops_mint(#[case] fault: Failure, #[case] message: &str) {
    let (state, shared) = setup(Memory::new(fault));
    let router = app(state);
    if message == MISSING {
        failure(
            get(router.clone(), GET).await,
            StatusCode::UNAUTHORIZED,
            MISSING,
        )
        .await;
    }
    failure(
        submit(router, PASSWORD).await,
        StatusCode::UNAUTHORIZED,
        message,
    )
    .await;
    assert_eq!(*shared.calls.lock().unwrap(), ["screen"]);
}

#[rstest]
#[case::text(Failure::Http, StatusCode::CONFLICT, "conflict")]
#[case::object(Failure::Object, StatusCode::TOO_MANY_REQUESTS, "slow down")]
#[case::other(
    Failure::Rollback,
    StatusCode::INTERNAL_SERVER_ERROR,
    "Failed to create onboarding session. Please retry the invitation link."
)]
#[tokio::test]
async fn releases_after_mint_failure(
    #[case] fault: Failure,
    #[case] status: StatusCode,
    #[case] message: &str,
) {
    let (state, shared) = setup(Memory::new(fault));
    let log = NamedTempFile::new().unwrap();
    let logger = fmt().with_writer(Arc::new(log.reopen().unwrap())).finish();
    let _guard = set_default(logger);
    let response = submit(app(state), PASSWORD).await;
    let logs = fs::read_to_string(log.path()).unwrap();
    assert_eq!(
        logs.contains("Failed to roll back onboarding invitation"),
        status == StatusCode::INTERNAL_SERVER_ERROR
    );
    if status == StatusCode::CONFLICT {
        let detail: Detail<String> = body(response, status).await;
        assert_eq!(detail.detail, message);
    } else {
        failure(response, status, message).await;
    }
    assert_eq!(
        *shared.calls.lock().unwrap(),
        ["screen", "commit", "revoke", "mint", "release"]
    );
}

#[derive(Deserialize)]
struct Logo {
    logo_url: String,
}

#[rstest]
#[case::local("/etc/logo", "")]
#[case::spaces(" https://test/logo ", "")]
#[case::remote("https://test/logo", "https://test/logo")]
#[case::http("http://test/logo", "http://test/logo")]
#[case::unset("", "")]
#[tokio::test]
async fn exposes_only_urls(#[case] value: &str, #[case] expected: &str) {
    let mut assets = assets_at(Path::new("unused"));
    assets.theme.logo_url = Some(value.to_owned());
    let router = routes(setup(Memory::new(Failure::None)).0, assets);
    let response: Logo = body(get(router, "/get_logo_url").await, StatusCode::OK).await;
    assert_eq!(response.logo_url, expected);
}

#[rstest]
#[case::dark("/get_image?theme=dark", "https://dark")]
#[case::light("/get_image", "http://light")]
#[case::icon("/get_favicon", "https://icon")]
#[tokio::test]
async fn redirects(#[case] path: &str, #[case] location: &str) {
    let directory = tempdir().unwrap();
    let mut assets = assets_at(directory.path());
    assets.theme.logo_url = Some(" http://light ".to_owned());
    assets.theme.logo_url_dark = Some(" https://dark ".to_owned());
    assets.theme.favicon_url = Some("https://icon".to_owned());
    let cache = directory.path().join("assets");
    assets.directory = Some(cache.clone());
    let response = get(routes(setup(Memory::new(Failure::None)).0, assets), path).await;
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers()[header::LOCATION], location);
    assert_eq!(cache.exists(), path != "/get_favicon");
}

async fn image(assets: Assets, path: &str, mime: &str, bytes: &[u8]) {
    let response = get(routes(setup(Memory::new(Failure::None)).0, assets), path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        bytes.len().to_string()
    );
    assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), bytes);
}

fn custom_images(root: &Path) -> Assets {
    let mut assets = assets_at(root);
    fs::create_dir_all(&assets.dashboard).unwrap();
    assets.theme.logo_url_dark = Some("~/bad".to_owned());
    assets.theme.logo_url = Some(" ~/image ".to_owned());
    assets.theme.favicon_url = Some("~/image".to_owned());
    fs::write(root.join("image"), b"GIF89a").unwrap();
    fs::write(root.join("bad"), b"<svg/>").unwrap();
    fs::write(assets.dashboard.join("favicon.ico"), b"icon").unwrap();
    fs::write(root.join("logo.png"), b"GIF87a").unwrap();
    fs::write(root.join("logo_dark.png"), b"GIF89a-dark").unwrap();
    fs::write(root.join("logo_monogram.png"), b"GIF89a-mono").unwrap();
    assets
}

#[tokio::test]
async fn validated_files_and_defaults() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let mut assets = custom_images(root);
    let dark = "/get_image?theme=dark";
    image(assets.clone(), dark, "image/gif", b"GIF89a").await;
    image(assets.clone(), "/get_favicon", "image/gif", b"GIF89a").await;
    assets.theme.favicon_url = Some("~/bad".to_owned());
    image(assets.clone(), "/get_favicon", "image/x-icon", b"icon").await;
    assets.theme.favicon_url = None;
    image(assets.clone(), "/get_favicon", "image/x-icon", b"icon").await;
    assets.theme.logo_url = Some(" ".to_owned());
    assets.directory = Some(Path::new("").to_path_buf());
    image(assets.clone(), dark, "image/gif", b"GIF89a-dark").await;
    assets.directory = Some(root.join("bad/cache"));
    image(assets.clone(), dark, "image/gif", b"GIF89a-dark").await;
    assets.directory = Some(root.join("cache"));
    image(
        assets.clone(),
        "/get_image?variant=monogram&theme=dark",
        "image/gif",
        b"GIF89a-mono",
    )
    .await;
    fs::write(root.join("cache/logo_dark.png"), b"GIF89a-cache").unwrap();
    image(assets.clone(), dark, "image/gif", b"GIF89a-cache").await;
    fs::write(root.join("cache/logo_dark.png"), b"bad").unwrap();
    image(assets.clone(), dark, "image/png", b"GIF87a").await;
    image(
        assets,
        "/get_image?theme=light&variant=full",
        "image/gif",
        b"GIF87a",
    )
    .await;
}

#[rstest]
#[case::logo("/get_image", "", "Default logo not found")]
#[case::icon("/get_favicon", "", "Default favicon not found")]
#[case::invalid("/get_favicon", "invalid", "Favicon not found")]
#[tokio::test]
async fn missing_assets(#[case] path: &str, #[case] icon: &str, #[case] message: &str) {
    let temp = tempdir().unwrap();
    let mut assets = assets_at(temp.path());
    assets.theme.favicon_url = Some(icon.to_owned());
    let response = get(routes(setup(Memory::new(Failure::None)).0, assets), path).await;
    let result: Detail<String> = body(response, StatusCode::NOT_FOUND).await;
    assert_eq!(result.detail, message);
}

#[rstest]
#[case::theme("/get_image?theme=auto")]
#[case::variant("/get_image?variant=icon")]
#[case::invite("/onboarding/get_token")]
#[tokio::test]
async fn invalid_query(#[case] path: &str) {
    let response = get(app(setup(Memory::new(Failure::None)).0), path).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn asset_selection_and_warnings() {
    let temp = tempdir().unwrap();
    let mut assets = assets_at(temp.path());
    assert_eq!(assets.assets_directory(), temp.path());
    assets.non_root = true;
    assert_eq!(
        assets.assets_directory(),
        Path::new("/var/lib/litellm/assets")
    );
    assets.directory = Some(temp.path().join("created"));
    assets.theme.favicon_url = Some("~/bad".to_owned());
    assets.theme.logo_url = Some("~/bad".to_owned());
    fs::write(temp.path().join("bad"), b"<svg/>").unwrap();
    let log = NamedTempFile::new().unwrap();
    let logger = fmt()
        .with_max_level(Level::DEBUG)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _guard = set_default(logger);
    let router = routes(setup(Memory::new(Failure::None)).0, assets);
    assert_eq!(
        get(router.clone(), "/get_image").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(router, "/get_favicon").await.status(),
        StatusCode::NOT_FOUND
    );
    let logs = fs::read_to_string(log.path()).unwrap();
    assert!(logs.contains("Created assets directory at"));
    assert!(logs.contains("Local asset"));
    assert!(logs.contains("Custom UI logo"));
    assert!(logs.contains("falling back to default favicon"));
}

#[rstest]
#[case::malformed("{", StatusCode::UNPROCESSABLE_ENTITY)]
#[case::limit(&"a".repeat(2_100_000),StatusCode::PAYLOAD_TOO_LARGE)]
#[case::invalid(
    r#"{"invitation_link":42,"user_id":"alice","password":null}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::missing("{}", StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn invalid_body(#[case] input: &str, #[case] expected: StatusCode) {
    let request = Request::post("/onboarding/claim_token")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(input.to_owned()))
        .unwrap();
    let router = app(setup(Memory::new(Failure::None)).0);
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn empty_master_refuses_signing() {
    let (mut state, _) = setup(Memory::new(Failure::None));
    state.master_key = Some(SecretString::from(""));
    let response = get(app(state), GET).await;
    let message = proxy(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "auth_error",
        "master_key",
    )
    .await;
    assert!(message.contains("Master Key not set"));
}

#[tokio::test]
async fn file_ranges_use_detected_type() {
    let temp = tempdir().unwrap();
    let router = routes(
        setup(Memory::new(Failure::None)).0,
        custom_images(temp.path()),
    );
    let response = get(router.clone(), "/get_image").await;
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert!(response.headers().contains_key(header::LAST_MODIFIED));
    let tag = response.headers()[header::ETAG].clone();
    let request = Request::get("/get_image")
        .header(header::RANGE, "bytes=2-4")
        .header(header::IF_RANGE, tag)
        .body(Body::empty())
        .unwrap();
    let partial = router.clone().oneshot(request).await.unwrap();
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes 2-4/6");
    assert_eq!(partial.headers()[header::CONTENT_TYPE], "image/gif");
    assert_eq!(to_bytes(partial.into_body(), 1024).await.unwrap(), "F89");
    let by_date = Request::get("/get_image")
        .header(header::RANGE, "bytes=2-4")
        .header(
            header::IF_RANGE,
            response.headers()[header::LAST_MODIFIED].clone(),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(by_date).await.unwrap().status(),
        StatusCode::PARTIAL_CONTENT
    );
    changed_range(router).await;
}

async fn changed_range(router: Router) {
    let multipart = Request::get("/get_image")
        .header(header::RANGE, "bytes=0-1,3-4")
        .body(Body::empty())
        .unwrap();
    let rejected = router.clone().oneshot(multipart).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(rejected.headers()[header::CONTENT_RANGE], "bytes */6");
    let changed = Request::get("/get_image")
        .header(header::RANGE, "bytes=2-4")
        .header(header::IF_RANGE, "old")
        .body(Body::empty())
        .unwrap();
    let full = router.oneshot(changed).await.unwrap();
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(to_bytes(full.into_body(), 1024).await.unwrap(), "GIF89a");
}
