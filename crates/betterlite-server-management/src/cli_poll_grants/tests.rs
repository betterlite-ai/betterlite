#![cfg(test)]

use super::routes;
use crate::cli_login_flow::cache::{DeleteError, Local, Store, Stores};
use crate::cli_login_flow::error::LoginError;
use crate::cli_login_flow::{Flow, decode_cli_flow};
use crate::sso_login_entry::state::SharedEntropy;
use crate::sso_pkce::VerifierEntropy;
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::session_token_codec::{TypedValue, decode_session_token};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher, diagnostics::TracingDiagnostics};
use chrono::DateTime;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use tower::ServiceExt as _;

const ID: &str = "cli-123456789abc";
const PATH: &str = "/sso/cli/poll/cli-123456789abc";
const HEADER: &str = "x-litellm-cli-poll-secret";
const TWO: &str = r#"{"user_id":"u","user_role":"internal_user","models":["private"],"teams":["a","b c"],"team_details":[{"team_id":"a","team_models":[]},{"team_id":"b c","team_alias":"Blue","team_models":["alpha"],"team_model_aliases":{"fast":"alpha"}}],"attribution_metadata":{"org":{"unit":"north"},"bad":null}}"#;

#[derive(Default)]
struct Draws(Mutex<Vec<usize>>);

impl VerifierEntropy for Draws {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(bytes.len());
        bytes.fill(7);
        Ok(())
    }
}

struct Harness {
    router: Router,
    stores: Stores,
    draws: Arc<Draws>,
    config: Config,
}

fn harness() -> Harness {
    let store = Local::new(Arc::new(|| 0.0_f64)).unwrap();
    let stores = Stores {
        local: Some(Arc::new(store)),
        redis: None,
    };
    let draws = Arc::new(Draws::default());
    let lookup = BTreeMap::from([("CLI_JWT_EXPIRATION_HOURS".to_owned(), "2".to_owned())]);
    let config = ConfigLoader { lookup }
        .load("general_settings: {master_key: test-master}")
        .unwrap();
    let router = routes(
        stores.clone(),
        &config,
        SharedEntropy(Arc::<Draws>::clone(&draws)),
        Arc::new(|| DateTime::UNIX_EPOCH),
    );
    Harness {
        router,
        stores,
        draws,
        config,
    }
}

fn flow(session: &str) -> Flow {
    let mut record = decode_cli_flow(
        br#"{"poll_secret_hash":"","sso_complete":true,"user_code_verified":true}"#,
    )
    .unwrap();
    record.poll_secret_hash = hash_token("poll");
    record.session_data = serde_json::from_str(session).unwrap();
    record
}

async fn get(router: &Router, path: &str, secret: Option<&str>, expected: u16) -> String {
    let mut builder = Request::get(path);
    if let Some(value) = secret {
        builder = builder.header(HEADER, value);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[rstest]
#[case::invalid("/sso/cli/poll/bad", None, 400)]
#[case::expired("/sso/cli/poll/cli-123456789xyz", None, 400)]
#[case::missing(PATH, None, 403)]
#[case::wrong(PATH, Some("incorrect"), 403)]
#[case::empty(PATH, Some(""), 403)]
#[case::not_member("/sso/cli/poll/cli-123456789abc?team_id=other", Some("poll"), 403)]
#[case::explicit_empty("/sso/cli/poll/cli-123456789abc?team_id=", Some("poll"), 403)]
#[tokio::test]
async fn rejects_before_mint(
    #[case] path: &str,
    #[case] secret: Option<&str>,
    #[case] status: u16,
) {
    let app = harness();
    app.stores.save(ID, &flow(TWO)).await.unwrap();
    let body = get(&app.router, path, secret, status).await;
    assert!(body.starts_with(r#"{"detail":"#));
    assert!(!body.contains("incorrect"));
    assert!(app.draws.0.lock().unwrap().is_empty());
    app.stores.load(ID).await.unwrap();
}

#[tokio::test]
async fn head_cannot_consume() {
    let app = harness();
    app.stores
        .save(ID, &flow(r#"{"user_id":"u","user_role":"internal_user"}"#))
        .await
        .unwrap();
    let request = Request::head(PATH)
        .header(HEADER, "poll")
        .body(Body::empty())
        .unwrap();
    let response = app.router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "GET");
    app.stores.load(ID).await.unwrap();
}

#[rstest]
#[case::login((false, true), TWO)]
#[case::confirmation((true, false), TWO)]
#[case::neither((false, false), TWO)]
#[case::missing_session((true, true), "null")]
#[tokio::test]
async fn pending_until_verified(#[case] flags: (bool, bool), #[case] data: &str) {
    let app = harness();
    let mut value = flow(data);
    (value.sso_complete, value.user_code_verified) = flags;
    app.stores.save(ID, &value).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 200).await;
    assert_eq!(body, r#"{"status":"pending"}"#);
    assert!(app.draws.0.lock().unwrap().is_empty());
    app.stores.load(ID).await.unwrap();
}

#[rstest]
#[case::missing("null")]
#[case::missing_models(r#"[{"team_id":"a"}]"#)]
#[case::empty("[]")]
#[case::unrelated(r#"[{"team_id":"b","team_models":[]}]"#)]
#[case::invalid_sibling(r#"[{"team_id":"a","team_models":[]},{"team_id":"b"}]"#)]
#[case::wrong_type(r#"{"team_id":"a","team_models":[]}"#)]
#[tokio::test]
async fn unknown_grant_fails_closed(#[case] details: &str) {
    let app = harness();
    let data = format!(
        r#"{{"user_id":"u","user_role":"internal_user","teams":["a"],"team_details":{details}}}"#
    );
    app.stores.save(ID, &flow(&data)).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 500).await;
    assert!(body.contains("model grants"));
    assert!(app.draws.0.lock().unwrap().is_empty());
    app.stores.load(ID).await.unwrap();
}

#[rstest]
#[case::missing("")]
#[case::empty(r#","team_details":[]"#)]
#[case::invalid(r#","team_details":true"#)]
#[tokio::test]
async fn fallback_is_display_only(#[case] field: &str) {
    let app = harness();
    let data = format!(r#"{{"user_id":"u","user_role":"internal_user","teams":["a","b"]{field}}}"#);
    app.stores.save(ID, &flow(&data)).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 200).await;
    let reply: TypedValue = serde_json::from_str(&body).unwrap();
    let expected = r#"{"status":"ready","user_id":"u","teams":["a","b"],"requires_team_selection":true,"team_details":[{"team_id":"a","team_alias":null},{"team_id":"b","team_alias":null}]}"#;
    assert_eq!(reply, serde_json::from_str::<TypedValue>(expected).unwrap());
    get(&app.router, &format!("{PATH}?team_id=a"), Some("poll"), 500).await;
    assert!(app.draws.0.lock().unwrap().is_empty());
}

#[derive(Deserialize)]
struct Credential {
    status: String,
    key: SecretString,
    user_id: String,
    team_id: Option<String>,
    teams: Vec<String>,
    team_details: Option<JsonData>,
    attribution_metadata: Option<BTreeMap<String, String>>,
}

impl Harness {
    fn claims(&self, reply: &Credential) -> TypedValue {
        let cipher = StoredCipher {
            settings: self.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        };
        let claims = decode_session_token(&cipher, reply.key.expose_secret().as_bytes()).unwrap();
        assert_eq!(
            claims["expires"],
            JsonData::String("1970-01-01T02:00:00.000+00:00".to_owned())
        );
        assert_eq!(claims["user_id"], JsonData::String("u".to_owned()));
        assert_eq!(
            claims["user_role"],
            JsonData::String("internal_user".to_owned())
        );
        assert!(!claims.contains_key("max_budget"));
        assert_eq!(reply.status, "ready");
        assert_eq!(reply.user_id, "u");
        claims
    }
}

#[tokio::test]
async fn selects_cached_authority() {
    let app = harness();
    app.stores.save(ID, &flow(TWO)).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 200).await;
    let choice: TypedValue = serde_json::from_str(&body).unwrap();
    let original: TypedValue = serde_json::from_str(TWO).unwrap();
    assert_eq!(choice["requires_team_selection"], JsonData::Bool(true));
    assert_eq!(choice["status"], JsonData::String("ready".to_owned()));
    assert_eq!(choice["teams"], original["teams"]);
    assert_eq!(choice["team_details"], original["team_details"]);
    assert_eq!(
        choice["attribution_metadata"],
        serde_json::from_str::<JsonData>(r#"{"org.unit":"north"}"#).unwrap()
    );
    assert!(!choice.contains_key("key"));
    assert!(app.draws.0.lock().unwrap().is_empty());
    let minted = get(
        &app.router,
        &format!("{PATH}?team_id=b+c"),
        Some("poll"),
        200,
    )
    .await;
    let reply: Credential = serde_json::from_str(&minted).unwrap();
    assert!(!minted.contains("requires_team_selection"));
    assert_eq!(reply.teams, ["a", "b c"]);
    assert_eq!(reply.team_id.as_deref(), Some("b c"));
    assert_eq!(reply.team_details.as_ref(), original.get("team_details"));
    assert_eq!(
        reply.attribution_metadata.as_ref().unwrap()["org.unit"],
        "north"
    );
    check_selected(&app.claims(&reply));
    get(&app.router, PATH, Some("poll"), 400).await;
}

#[tokio::test]
async fn empty_grant_is_known() {
    let app = harness();
    let data = r#"{"user_id":"u","user_role":"internal_user","teams":["a"],"team_details":[{"team_id":"a","team_models":[]}]}"#;
    app.stores.save(ID, &flow(data)).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 200).await;
    assert!(!body.contains("attribution_metadata"));
    let reply: Credential = serde_json::from_str(&body).unwrap();
    assert_eq!(reply.team_id.as_deref(), Some("a"));
    let claims = app.claims(&reply);
    assert_eq!(claims["team_id"], JsonData::String("a".to_owned()));
    assert_eq!(claims["team_models"], JsonData::Array(Vec::new()));
}

#[tokio::test]
async fn teamless_keeps_user_models() {
    let app = harness();
    let data = r#"{"user_id":"u","user_role":"internal_user","models":["own"],"attribution_metadata":{"empty":[]}}"#;
    app.stores.save(ID, &flow(data)).await.unwrap();
    let body = get(&app.router, PATH, Some("poll"), 200).await;
    assert!(body.contains(r#""team_id":null"#));
    assert!(body.contains(r#""team_details":null"#));
    assert!(!body.contains("attribution_metadata"));
    let reply: Credential = serde_json::from_str(&body).unwrap();
    let claims = app.claims(&reply);
    assert!(!claims.contains_key("team_id"));
    assert_eq!(
        claims["models"],
        serde_json::from_str::<JsonData>(r#"["own"]"#).unwrap()
    );
}

#[tokio::test]
async fn mint_error_preserves_flow() {
    let app = harness();
    app.stores
        .save(ID, &flow(r#"{"user_id":"u","user_role":"bad"}"#))
        .await
        .unwrap();
    get(&app.router, PATH, Some("poll"), 500).await;
    app.stores.load(ID).await.unwrap();
}

struct FailedDelete(Arc<Draws>);

#[async_trait]
impl Store for FailedDelete {
    async fn read(&self, _: &str) -> Result<Option<String>, LoginError> {
        Ok(Some(serde_json::to_string(&flow(TWO)).unwrap()))
    }
    async fn write(&self, _: &str, _: String, _: u32) -> Result<(), LoginError> {
        panic!("unexpected write")
    }
    async fn increment(&self, _: &str, _: u32) -> Result<u32, LoginError> {
        panic!("unexpected increment")
    }
    async fn delete(&self, key: &str) -> Result<(), DeleteError> {
        assert_eq!(key, format!("cli_sso_session:flow:{ID}"));
        assert_eq!(*self.0.0.lock().unwrap(), [16, 12]);
        Err(DeleteError::Unavailable)
    }
}

#[tokio::test]
async fn delete_failure_after_mint() {
    let mut app = harness();
    app.stores.save(ID, &flow(TWO)).await.unwrap();
    app.stores.redis = Some(Arc::new(FailedDelete(Arc::clone(&app.draws))));
    let router = routes(
        app.stores.clone(),
        &app.config,
        SharedEntropy(Arc::<Draws>::clone(&app.draws)),
        Arc::new(|| DateTime::UNIX_EPOCH),
    );
    let body = get(&router, &format!("{PATH}?team_id=a"), Some("poll"), 500).await;
    assert!(!body.contains("litellm_login_"));
    assert_eq!(*app.draws.0.lock().unwrap(), [16, 12]);
    app.stores.redis = None;
    assert!(matches!(
        app.stores.load(ID).await,
        Err(LoginError::Expired)
    ));
}

fn check_selected(claims: &TypedValue) {
    assert_eq!(claims["team_id"], JsonData::String("b c".to_owned()));
    assert_eq!(claims["team_alias"], JsonData::String("Blue".to_owned()));
    assert_eq!(claims["models"], JsonData::Array(Vec::new()));
    assert_eq!(
        claims["team_models"],
        serde_json::from_str::<JsonData>(r#"["alpha"]"#).unwrap()
    );
    assert_eq!(
        claims["team_model_aliases"],
        serde_json::from_str::<JsonData>(r#"{"fast":"alpha"}"#).unwrap()
    );
}

mod browser;
mod redis;
