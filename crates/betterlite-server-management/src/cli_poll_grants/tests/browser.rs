#![cfg(test)]

use super::{Credential, get};
use crate::sso::{
    public_routes,
    tests::{App, provider, publish, setup_cli},
};
use crate::sso_user_sync::service::SsoUserLookup;
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

const LOGIN: &str = "https://proxy.example/sso/cli/start";
const STORED: &str =
    r#"{"user_id":"u","user_role":"internal_user","models":["own"],"teams":["deleted","t"]}"#;

struct Lookup(&'static str);

#[async_trait]
impl SsoUserLookup for Lookup {
    async fn find_user(
        &self,
        user_id: Option<&str>,
        email: Option<&str>,
    ) -> Option<LiteLLMUserTable> {
        assert_eq!(user_id, Some("alice"));
        assert_eq!(email, Some("alice@example.org"));
        Some(serde_json::from_str(self.0).unwrap())
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Deserialize)]
struct Start {
    login_id: String,
    poll_secret: SecretString,
    user_code: String,
}

async fn start(router: &Router) -> Start {
    let request = Request::post(LOGIN).body(Body::empty()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn callback(app: &App, router: &Router, login: &Start, status: u16) -> String {
    let idp = provider(&app.env, "alice");
    let state = format!(
        "litellm-session-token:{}:{}:more",
        login.login_id, login.user_code
    );
    let request = Request::get(format!(
        "https://proxy.example/sso/callback?code=ok&state={state}"
    ))
    .header(header::COOKIE, format!("sso_state={state}"))
    .body(Body::empty())
    .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    idp.token.finish().unwrap();
    idp.profile.finish().unwrap();
    assert_eq!(response.status().as_u16(), status);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let bytes = to_bytes(response.into_body(), 0x4000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn pending(router: &Router, login: &Start) {
    let path = format!("/sso/cli/poll/{}", login.login_id);
    let body = get(router, &path, Some(login.poll_secret.expose_secret()), 200).await;
    assert_eq!(body, r#"{"status":"pending"}"#);
}

async fn confirm(router: &Router, login: &Start, form: String, status: StatusCode) {
    let request = Request::post(format!(
        "https://proxy.example/sso/cli/complete/{}",
        login.login_id
    ))
    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
    .body(Body::from(form))
    .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
}

async fn authorize(app: &App, router: &Router) -> Start {
    let login = start(router).await;
    pending(router, &login).await;
    let page = callback(app, router, &login, 200).await;
    assert!(page.contains(&format!("value=\"{}:more\"", login.user_code)));
    assert!(page.contains(&format!(
        "action=\"https://alice.example/sso/cli/complete/{}\"",
        login.login_id
    )));
    let token = page
        .split_once(r#"name="browser_complete_token" value=""#)
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert_eq!(token.len(), 43);
    pending(router, &login).await;
    let form = format!("user_code={}", login.user_code);
    confirm(router, &login, form.clone(), StatusCode::BAD_REQUEST).await;
    confirm(
        router,
        &login,
        format!("user_code=invalid&browser_complete_token={token}"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    pending(router, &login).await;
    confirm(
        router,
        &login,
        format!("{form}&browser_complete_token={token}"),
        StatusCode::OK,
    )
    .await;
    login
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["cli"]).url.map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), schema)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).build().unwrap();
    pool.get().await.unwrap().batch_execute(r#"
        INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,models) VALUES ('t','Blue',ARRAY['alpha']);
        INSERT INTO "LiteLLM_UserTable" (user_id,metadata) VALUES ('u','{"org":{"existing":"kept"}}');
    "#).await.unwrap();
    (fixture, pool)
}

#[tokio::test]
async fn browser_and_cli_transcript() {
    let (fixture, pool) = database().await;
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    let app = setup_cli(store, Arc::new(Lookup(STORED))).await;
    let router = public_routes(&app.services).unwrap();
    let login = authorize(&app, &router).await;
    let path = format!("/sso/cli/poll/{}", login.login_id);
    let secret = Some(login.poll_secret.expose_secret());
    get(&router, &format!("{path}?team_id=deleted"), secret, 403).await;
    get(&router, &path, Some("wrong"), 403).await;
    let body = get(&router, &path, secret, 200).await;
    let reply: Credential = serde_json::from_str(&body).unwrap();
    assert_eq!(reply.teams, ["t"]);
    assert_eq!(reply.team_id.as_deref(), Some("t"));
    assert_eq!(reply.attribution_metadata.unwrap()["org.login"], "alice");
    assert!(reply.key.expose_secret().starts_with("litellm_login_"));
    assert!(body.contains(r#""team_models":["alpha"]"#));
    assert!(body.contains(r#""team_alias":"Blue""#));
    get(&router, &path, secret, 400).await;
    let query = r#"SELECT metadata #>> '{org,login}', metadata #>> '{org,existing}'
        FROM "LiteLLM_UserTable" WHERE user_id='u'"#;
    let row = pool
        .get()
        .await
        .unwrap()
        .query_one(query, &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "alice");
    assert_eq!(row.get::<_, String>(1), "kept");
    pool.close();
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::unresolved(STORED, None, 500, "team model grants")]
#[case::empty_user(r#"{"user_id":""}"#, None, 500, "user information")]
#[case::domain(STORED, Some("another.test"), 401, "auth_error")]
#[tokio::test]
async fn refused_callback_stays_pending(
    #[case] user: &'static str,
    #[case] domain: Option<&str>,
    #[case] status: u16,
    #[case] message: &str,
) {
    let app = setup_cli(PostgresStore { pool: None }, Arc::new(Lookup(user))).await;
    publish(&app.env, &[("ALLOWED_EMAIL_DOMAINS", domain)]);
    let router = public_routes(&app.services).unwrap();
    let login = start(&router).await;
    let body = callback(&app, &router, &login, status).await;
    assert!(body.contains(message));
    pending(&router, &login).await;
}

#[tokio::test]
async fn replacement_needs_confirmation() {
    let user = Lookup(r#"{"user_id":"u","user_role":"internal_user","models":["own"]}"#);
    let app = setup_cli(PostgresStore { pool: None }, Arc::new(user)).await;
    let router = public_routes(&app.services).unwrap();
    let login = authorize(&app, &router).await;
    let page = callback(&app, &router, &login, 200).await;
    assert!(page.contains("browser_complete_token"));
    pending(&router, &login).await;
}
