#![cfg(test)]

use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use betterlite_auth::agent_access::reads::HumanSources as _;
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator as _, key_identity};
use betterlite_auth::auth_key_validation::ports::{TeamLookup, TeamSource as _};
use betterlite_auth::identity_store::IdentityStore;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_refresh::handle::PoolTransport;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::compose::compose;
use super::error::InstallError;
use super::{InstalledKeys, Slot};
use crate::app::agents::services::AgentServices;
use crate::app::mcp::state::McpState;
use crate::auth::master_database_auth::DatabaseTeams;
use crate::routes;
use crate::routes::tests::{
    ReplicaPair, auth_database, executor_and_shared, state_for, state_over,
};
use crate::shared_ports::tests::support::dead_store;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

const MASTER_KEY: &str = "secret-master-key";
const MEMBER_ROUTE: &str = "/v1/models";
const ADMIN_ROUTE: &str = "/auto_router/shadow_eval";
const UI_TEAM_ROUTE: &str = "/team/filter/ui";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) async fn database() -> PostgresFixture {
    let url = Environment::parse_from(["auth-key-lookup-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements()
        .await
        .expect("the pinned schema provides statements");
    PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a Postgres database fixture")
}

// A database URL parses into a pool without connecting, so a state built from this composes the shared key lookup.
pub(crate) fn shared_config() -> Config {
    config(Some(&SecretString::from(
        "postgresql://betterlite:betterlite@127.0.0.1:5432/betterlite",
    )))
}

pub(crate) fn config(database: Option<&SecretString>) -> Config {
    let database_line = database.map_or_else(String::new, |url| {
        format!("  database_url: {}\n", url.expose_secret())
    });
    let text = format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{database_line}model_list:\n  - model_name: seeded-model\n    litellm_params: {{model: openai/seeded-model-upstream}}\n"
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&text)
    .expect("the test config loads")
}

// the generate handler takes the background tracker production layers onto the router (server.rs L215-L217)
fn application(state: &Arc<ServerState>) -> Router {
    routes::tests::router(Arc::clone(state), Router::new(), Router::new())
        .layer(Extension(TaskTracker::new()))
}

async fn send(application: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = application
        .clone()
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    (
        status,
        String::from_utf8(body.to_vec()).expect("the response body is UTF-8"),
    )
}

async fn get(application: &Router, path: &str, token: &str) -> (StatusCode, String) {
    let request = Request::get(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("the request builds");
    send(application, request).await
}

async fn post(
    application: &Router,
    path: &str,
    token: &str,
    payload: &str,
) -> (StatusCode, String) {
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_owned()))
        .expect("the request builds");
    send(application, request).await
}

// the rows the login reads: the user row holds the role, its key row the hash of the token
struct SeedKey<'key> {
    token: &'key str,
    user_id: &'key str,
    role: &'key str,
    blocked: bool,
    expired: bool,
    team_id: Option<&'key str>,
}

const fn member_key() -> SeedKey<'static> {
    SeedKey {
        token: "sk-member-token",
        user_id: "member-owner",
        role: "internal_user",
        blocked: false,
        expired: false,
        team_id: None,
    }
}

async fn connect(fixture: &PostgresFixture) -> (tokio_postgres::Client, JoinSet<()>) {
    let (client, connection) = tokio_postgres::connect(fixture.options.url.expose_secret(), NoTls)
        .await
        .expect("the fixture database accepts a client");
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        connection
            .await
            .expect("the fixture database connection stays up");
    });
    (client, driver)
}

async fn seed(fixture: &PostgresFixture, keys: &[SeedKey<'_>]) {
    let (client, _driver) = connect(fixture).await;
    for key in keys {
        let user_params: &[&(dyn ToSql + Sync)] = &[&key.user_id, &key.role];
        client
            .execute(
                r#"INSERT INTO "LiteLLM_UserTable" ("user_id","user_role") VALUES ($1,$2)"#,
                user_params,
            )
            .await
            .expect("the seeded user inserts");
        let hashed = hash_token(key.token);
        // expires is timestamp(3) without a time zone, so the moment is a plain timestamp literal
        let statement = if key.expired {
            r#"INSERT INTO "LiteLLM_VerificationToken" ("token","user_id","blocked","models","expires","team_id") VALUES ($1,$2,$3,'{}',TIMESTAMP '2020-01-01 00:00:00',$4)"#
        } else {
            r#"INSERT INTO "LiteLLM_VerificationToken" ("token","user_id","blocked","models","team_id") VALUES ($1,$2,$3,'{}',$4)"#
        };
        let key_params: &[&(dyn ToSql + Sync)] =
            &[&hashed, &key.user_id, &key.blocked, &key.team_id];
        client
            .execute(statement, key_params)
            .await
            .expect("the seeded key inserts");
    }
}

// the team row validation reads for a key that names one; its metadata lets the snapshot test tell the row apart
async fn seed_team(fixture: &PostgresFixture, team_id: &str, metadata: &str) {
    let (client, _driver) = connect(fixture).await;
    client
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" ("team_id","metadata") VALUES ($1,$2::text::jsonb)"#,
            &[&team_id, &metadata],
        )
        .await
        .expect("the seeded team inserts");
}

// the budget the member checks read through the membership's included row
async fn seed_membership(fixture: &PostgresFixture) {
    let (client, _driver) = connect(fixture).await;
    client
        .execute(
            r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, created_by, updated_by) VALUES ('budget-member', 10.0, 'tester', 'tester')"#,
            &[],
        )
        .await
        .expect("the seeded budget inserts");
    client
        .execute(
            r#"INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id, budget_id) VALUES ('member-owner', 'team-red', 'budget-member')"#,
            &[],
        )
        .await
        .expect("the seeded membership inserts");
}

async fn update_member_budget(fixture: &PostgresFixture, max_budget: &str) {
    let (client, _driver) = connect(fixture).await;
    let statement = format!(
        r#"UPDATE "LiteLLM_BudgetTable" SET max_budget = {max_budget} WHERE budget_id = 'budget-member'"#
    );
    client
        .execute(statement.as_str(), &[])
        .await
        .expect("the budget update lands");
}

fn budget_of(membership: &LiteLLMTeamMembership) -> Option<Decimal> {
    match membership.litellm_budget_table.as_ref()? {
        MembershipBudget::Full(row) => row.budget.max_budget,
        MembershipBudget::Base(row) => row.max_budget,
    }
}

#[tokio::test]
async fn admin_key_reaches_an_admin_route() {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-admin-token",
            user_id: "admin-owner",
            role: "proxy_admin",
            blocked: false,
            expired: false,
            team_id: None,
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), ADMIN_ROUTE, "sk-admin-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn member_key_lists_models() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-member-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("seeded-model"), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn member_key_is_refused_an_admin_route() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), ADMIN_ROUTE, "sk-member-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

// LiteLLM's internal-user branch allows every key-management route to a key whose owner role is internal_user (route_checks.py L329-L330).
#[tokio::test]
async fn member_key_generates_a_key() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = post(
        &application(&state),
        "/key/generate",
        "sk-member-token",
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"key\":\"sk-"), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

// The admin key, two teams and the config-only deployment the key generation weights tests validate against.
async fn weights_fixture() -> (PostgresFixture, Router) {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-admin-token",
            user_id: "admin-owner",
            role: "proxy_admin",
            blocked: false,
            expired: false,
            team_id: None,
        }],
    )
    .await;
    seed_team(&fixture, "team-a", "{}").await;
    seed_team(&fixture, "team-b", "{}").await;
    let database_line = format!("  database_url: {}\n", fixture.options.url.expose_secret());
    let text = format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{database_line}model_list:\n  - model_name: public\n    litellm_params: {{model: openai/public-upstream, api_key: k}}\n    model_info: {{id: dep-team-a, team_id: team-a, team_public_model_name: public}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&text)
    .expect("the test config loads");
    let state = state_for(&config);
    (fixture, application(&state))
}

// Key generation reads the configured team deployment by its public name for its own team and hides it from another.
#[tokio::test]
async fn key_generation_reads_configured_team_deployments_for_weights() {
    let (fixture, app) = weights_fixture().await;
    let own = post(
        &app,
        "/key/generate",
        "sk-admin-token",
        r#"{"user_id":"admin-owner","team_id":"team-a","router_settings":{"weights":{"public":{"dep-team-a":1}}}}"#,
    )
    .await;
    assert_eq!(own.0, StatusCode::OK, "{}", own.1);
    let foreign = post(
        &app,
        "/key/generate",
        "sk-admin-token",
        r#"{"user_id":"admin-owner","team_id":"team-b","router_settings":{"weights":{"public":{"dep-team-a":1}}}}"#,
    )
    .await;
    assert_eq!(foreign.0, StatusCode::BAD_REQUEST, "{}", foreign.1);
    let oversized = format!(
        r#"{{"router_settings":{{"weights":{{"public":{{"dep-team-a":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let (status, body) = post(&app, "/key/generate", "sk-admin-token", &oversized).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("router settings exceed one MiB"), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

// LiteLLM's admin-viewer branch refuses key management before any role fallback (route_checks.py L321-L323).
#[tokio::test]
async fn viewer_key_is_refused_key_management() {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-viewer-token",
            user_id: "viewer-owner",
            role: "proxy_admin_viewer",
            blocked: false,
            expired: false,
            team_id: None,
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = post(
        &application(&state),
        "/key/generate",
        "sk-viewer-token",
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("an admin viewer may not call /key/generate"),
        "{body}"
    );
    fixture.close_async().await.expect("the fixture closes");
}

// LiteLLM refuses this route with its own sentence and the member key's role and masked user_id (route_checks.py L246-L256).
#[tokio::test]
async fn member_key_is_refused_the_ui_route_with_litellms_message() {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-ui-member-token",
            user_id: "u1",
            role: "internal_user",
            blocked: false,
            expired: false,
            team_id: None,
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), UI_TEAM_ROUTE, "sk-ui-member-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(
        body.contains(
            "Authentication Error, Only proxy admin can be used to generate, delete, update info for new keys/users/teams. Route=/team/filter/ui. Your role=internal_user. Your user_id=***"
        ),
        "{body}"
    );
    fixture.close_async().await.expect("the fixture closes");
}

// only the shared policy's admin-only sentence is rewritten; a configured admin-only route keeps its own message
#[tokio::test]
async fn configured_admin_only_route_keeps_its_message() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let mut configuration = config(Some(&fixture.options.url));
    configuration.sections.auth_route_policy.admin_only_routes =
        Some(vec![MEMBER_ROUTE.to_owned()]);
    let state = state_for(&configuration);
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-member-token").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.contains("/v1/models is one of general_settings.admin_only_routes"),
        "{body}"
    );
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn unknown_key_is_not_found() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-not-seeded-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("Invalid proxy server token passed"), "{body}");
    assert!(
        body.contains("\"type\":\"token_not_found_in_db\""),
        "{body}"
    );
    assert!(body.contains("\"param\":\"key\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(!body.contains("No connected db."), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn expired_key_is_refused() {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-expired-token",
            user_id: "expired-owner",
            role: "internal_user",
            blocked: false,
            expired: true,
            team_id: None,
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-expired-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("\"type\":\"expired_key\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn blocked_key_is_refused() {
    let fixture = database().await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-blocked-token",
            user_id: "blocked-owner",
            role: "internal_user",
            blocked: true,
            expired: false,
            team_id: None,
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-blocked-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("Key is blocked"), "{body}");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn no_database_installs_nothing() {
    let state = state_for(&config(None));
    assert!(Slot::composed(&state.auth_key_lookup).is_none());
    let (status, body) = get(&application(&state), MEMBER_ROUTE, "sk-member-token").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body,
        r#"{"error":{"message":"No connected db.","type":"no_db_connection","param":null,"code":"400"}}"#
    );
    assert!(Slot::composed(&state.auth_key_lookup).is_none());
}

#[tokio::test]
async fn invalid_database_configuration_leaves_the_test_server_disconnected() {
    let mut settings = shared_config();
    settings.sections.database_urls.config_url = Some(SecretString::from("not a database url"));
    let state = state_for(&settings);
    assert!(state.shared.db.is_none());
    assert!(state.shared.db_reconnect.is_none());
    assert!(Slot::install(&state).await.is_none());
}

#[tokio::test]
async fn a_store_without_its_reconnect_cannot_install_key_auth() {
    let settings = shared_config();
    let writer = Arc::new(dead_store());
    let stores = RoutedStores::writer_only(Arc::clone(&writer));
    let state = state_over(&settings, Some(stores));
    assert!(Arc::ptr_eq(state.shared.db.as_ref().unwrap(), &writer));
    assert!(state.shared.db_reconnect.is_none());
    let result = compose(&state, &state.auth_key_lookup.tasks);
    assert!(matches!(result, Err(InstallError::NoDatabase)));
    assert!(state.identity_store.store().is_none());
    assert!(Slot::install(&state).await.is_none());
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    assert!(callers.bridge.subjects.store.key_lookups.reader.is_none());
}

#[tokio::test]
async fn agent_and_mcp_readers_use_the_serving_database_and_auth_timeouts() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let mut settings = config(Some(&fixture.options.url));
    settings.sections.auth_reconnect.auth_timeout = Duration::from_secs(7);
    settings.sections.auth_reconnect.auth_lock_timeout = Duration::from_millis(250);
    let state = state_for(&settings);
    let services = AgentServices::new(&settings, &state.shared);
    let key = member_key();
    let hash = SecretString::from(hash_token(key.token));
    let auth = services
        .access
        .humans
        .reload_admitted_key(&hash, true)
        .await
        .unwrap();
    assert_eq!(key_identity(&auth).user_id.as_deref(), Some(key.user_id));
    let mcp = McpState::shared(&state);
    let callers = mcp.identity.callers.as_ref().unwrap();
    let keys = &callers.bridge.subjects.store.key_lookups;
    let reader = keys.reader.as_ref().unwrap();
    let view = reader
        .fetch(hash.expose_secret(), false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.token.user_id.as_deref(), Some(key.user_id));
    let client = reader.reconnect.as_ref().unwrap().lock().await;
    assert_eq!(client.reconnect_timeout_seconds(), Some(7.0_f64));
    assert_eq!(client.reconnect_lock_timeout_seconds(), Some(0.25_f64));
    drop(client);
    fixture.close_async().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn concurrent_failures_on_one_reader_observe_the_serving_lock_timeout() {
    let mut settings = shared_config();
    settings.sections.auth_reconnect.auth_timeout = Duration::from_secs(30);
    settings.sections.database_failures.deadline_seconds = 60.0;
    let state = state_for(&settings);
    // The closed replica fails immediately. The writer has no permits, so its first probe stays pending.
    let transport = PoolTransport { max_size: Some(0) };
    let (mut stores, reconnect) = auth_database(&settings, Some(&transport)).unwrap();
    let writer = Arc::clone(&stores.writer);
    let pool = writer.pool.as_ref().unwrap();
    stores.reader = Arc::clone(state.shared.db.as_ref().unwrap());
    stores.reader.pool.as_ref().unwrap().close();
    let reader = state
        .shared
        .key_reader(
            &settings.sections.database_failures,
            stores,
            &reconnect,
            &state.auth_key_lookup.tasks,
        )
        .unwrap();
    // Two backoffs take at most three seconds, leaving time for the 100 ms lock wait.
    let window = Duration::from_secs(4);
    let mut first = pin!(reader.fetch("sk-first", false, None));
    timeout(window, first.as_mut()).await.unwrap_err();
    assert_eq!(pool.status().waiting, 1);
    let shared_client = reader.reconnect.as_ref().unwrap();
    drop(shared_client.try_lock().unwrap());
    let second = timeout(window, reader.fetch("sk-second", false, None))
        .await
        .expect("the second request is bounded by the serving lock timeout");
    assert!(matches!(
        second,
        Err(KeyLookupError::Lookup(DbLookupError::Database(_)))
    ));
    assert_eq!(pool.status().waiting, 1);
}

// A single fault recovers within get_data. Only an outage across all three attempts reaches the auth reconnect.
const TRANSPORT_FAILURES: &str = r#"
CREATE SEQUENCE key_reads;
CREATE FUNCTION read_key() RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN
    IF nextval('key_reads') IN (FAILED_READS) THEN
        RAISE EXCEPTION 'transient database failure' USING ERRCODE = '08006';
    END IF;
    RETURN true;
END;
$$;
ALTER TABLE "LiteLLM_VerificationToken" RENAME TO original_tokens;
CREATE VIEW "LiteLLM_VerificationToken" AS SELECT * FROM original_tokens WHERE read_key();
"#;

#[tokio::test]
async fn composed_key_read_retries_a_transport_fault_through_the_shared_reconnect() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let client = state.shared.db.as_ref().unwrap().session().await.unwrap();
    let faults = TRANSPORT_FAILURES.replace("FAILED_READS", "1, 3, 4, 5");
    client.batch_execute(&faults).await.unwrap();
    let reconnect = state.shared.db_reconnect.as_ref().unwrap();
    let unavailable = &reconnect.policy.engine().availability.writer_unavailable;
    unavailable.store(true, Ordering::SeqCst);
    let keys = Slot::install(&state).await.unwrap();
    let key = member_key();
    let first = keys.authenticate(key.token).await.unwrap();
    assert_eq!(first.hashed_token, hash_token(key.token));
    let counter = "SELECT last_value FROM key_reads";
    let reads = client.query_one(counter, &[]).await.unwrap();
    assert_eq!(reads.get::<_, i64>(0), 2);
    assert!(unavailable.load(Ordering::SeqCst));
    let installed = Slot::composed(&state.auth_key_lookup).unwrap();
    installed
        .invalidation
        .auth
        .delete_sync(&first.hashed_token)
        .unwrap();
    let recovered = keys.authenticate(key.token).await.unwrap();
    assert_eq!(
        key_identity(&recovered.auth).user_id.as_deref(),
        Some(key.user_id)
    );
    assert!(!unavailable.load(Ordering::SeqCst));
    let total = client.query_one(counter, &[]).await.unwrap();
    assert_eq!(total.get::<_, i64>(0), 6);
    drop(client);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn deprecated_key_reconnects_after_the_active_read_exhausts_its_retries() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let mut settings = config(Some(&fixture.options.url));
    settings.sections.database_failures.deadline_seconds = 30.0;
    let state = state_for(&settings);
    let client = state.shared.db.as_ref().unwrap().session().await.unwrap();
    let old = "sk-deprecated";
    let grace = r#"INSERT INTO "LiteLLM_DeprecatedVerificationToken" (id, token, active_token_id, revoke_at)
        SELECT 'old', $1, token, now() + interval '1 hour' FROM "LiteLLM_VerificationToken""#;
    client.execute(grace, &[&hash_token(old)]).await.unwrap();
    // Both the deprecated lookup and its active-key hop make up to three attempts.
    let faults = TRANSPORT_FAILURES.replace("FAILED_READS", "1,2,3,4,5,6,7,8,9");
    client.batch_execute(&faults).await.unwrap();
    let keys = Slot::install(&state).await.unwrap();
    let recovered = keys.authenticate(old).await.unwrap();
    assert_eq!(
        key_identity(&recovered.auth).user_id.as_deref(),
        Some(member_key().user_id)
    );
    let reads = client
        .query_one("SELECT last_value FROM key_reads", &[])
        .await
        .unwrap();
    assert_eq!(reads.get::<_, i64>(0), 10);
    drop(client);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn master_key_record_is_cached() {
    let fixture = database().await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), MEMBER_ROUTE, MASTER_KEY).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("seeded-model"), "{body}");
    assert!(Slot::composed(&state.auth_key_lookup).is_some());
    // the master record is written beside the request, so the test closes the tracker and waits for it
    state.auth_key_lookup.tasks.close();
    timeout(Duration::from_secs(10), state.auth_key_lookup.tasks.wait())
        .await
        .expect("the master cache write finishes");
    let hashed = hash_token(MASTER_KEY);
    let store = state
        .identity_store
        .store()
        .expect("the database installs the identity store");
    let principal = store
        .resolve(&hashed)
        .await
        .expect("the master record answers from the cache");
    let token =
        IdentityStore::key_from_principal(&principal).expect("the principal carries its key");
    let identity = key_identity(&token);
    assert_eq!(identity.user_id.as_deref(), Some(LITELLM_PROXY_ADMIN_NAME));
    assert_eq!(identity.user_role, Some(UserRole::ProxyAdmin));
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn installs_once() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let application = application(&state);
    let (first_status, first_body) = get(&application, MEMBER_ROUTE, "sk-member-token").await;
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    let installed =
        Slot::composed(&state.auth_key_lookup).expect("the database installs the composition");
    let installed_authenticator = Arc::clone(&installed.authenticator);
    let (second_status, second_body) = get(&application, MEMBER_ROUTE, "sk-member-token").await;
    assert_eq!(second_status, StatusCode::OK, "{second_body}");
    let reinstalled =
        Slot::composed(&state.auth_key_lookup).expect("the installed composition stays");
    assert!(Arc::ptr_eq(
        &installed_authenticator,
        &reinstalled.authenticator
    ));
    fixture.close_async().await.expect("the fixture closes");
}

// The accessors only read what the one installation stored, so a concurrent caller never builds a second composition.
fn assert_composition_fields_share_slot(state: &Arc<ServerState>) {
    let composition = Slot::composed(&state.auth_key_lookup).expect("the slot composes");
    let installed = Arc::clone(&composition.invalidation);
    let observed =
        Slot::composed(&state.auth_key_lookup).expect("the accessor returns the composition");
    assert!(Arc::ptr_eq(&observed.cache, &composition.cache));
    assert!(Arc::ptr_eq(&observed.invalidation, &installed));
}

#[tokio::test]
async fn accessors_share_the_one_installation() {
    let state = state_for(&shared_config());
    assert!(Slot::composed(&state.auth_key_lookup).is_none());
    let (left_result, right_result) = tokio::join!(Slot::install(&state), Slot::install(&state));
    let built = left_result.expect("the first install builds the composition");
    let shared = right_result.expect("the second install shares the composition");
    assert!(Arc::ptr_eq(&built, &shared));
    assert_composition_fields_share_slot(&state);
}

async fn evict_member_budget(state: &Arc<ServerState>) {
    let invalidation = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.invalidation))
        .expect("the slot hands out its writer");
    let inflight = MembershipInflight::<()>::default();
    invalidation
        .invalidate_team_member_spend(&inflight, "member-owner", "team-red", None)
        .await
        .expect("the eviction reaches the shared cache");
}

// A budget reset evicts the membership the central checks read, not a cache of the route's own.
#[tokio::test]
async fn a_member_budget_reset_evicts_the_membership_reader_cache() {
    let fixture = database().await;
    seed_team(&fixture, "team-red", "{}").await;
    seed_membership(&fixture).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    assert!(Slot::install(&state).await.is_some(), "the slot installs");
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(
            &state,
            || routed_stores(&state),
            &state.auth_key_lookup.tasks,
        )
        .expect("the central ports build");
    let memberships = ports
        .member_checks
        .memberships
        .as_deref()
        .expect("the database installs the membership source");
    let warmed = memberships
        .team_membership("member-owner", "team-red")
        .await
        .expect("the membership loads")
        .expect("the member exists");
    assert_eq!(budget_of(&warmed), Some(Decimal::new(10, 0)));
    update_member_budget(&fixture, "20.0").await;
    evict_member_budget(&state).await;
    let reset = memberships
        .team_membership("member-owner", "team-red")
        .await
        .expect("the membership reloads")
        .expect("the member still exists");
    assert_eq!(budget_of(&reset), Some(Decimal::new(20, 0)));
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn installed_keys_follow_the_database() {
    let fixture = database().await;
    seed(&fixture, &[member_key()]).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let keys = InstalledKeys {
        state: Arc::clone(&state),
    };
    let outcome = keys
        .authenticate("sk-member-token")
        .await
        .expect("the seeded key authenticates");
    assert_eq!(outcome.hashed_token, hash_token("sk-member-token"));
    assert_eq!(
        key_identity(&outcome.auth).user_id.as_deref(),
        Some("member-owner")
    );
    let refused = keys.authenticate("sk-not-seeded-token").await;
    let refusal = refused.as_ref().err();
    assert!(
        matches!(&refused, Err(KeyLookupError::MissingKey { .. })),
        "{refusal:?}"
    );
    assert!(Slot::composed(&state.auth_key_lookup).is_some());
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn admin_key_with_a_team_reaches_an_admin_route() {
    let fixture = database().await;
    seed_team(&fixture, "team-red", "{}").await;
    seed(
        &fixture,
        &[SeedKey {
            token: "sk-team-admin-token",
            user_id: "team-admin-owner",
            role: "proxy_admin",
            blocked: false,
            expired: false,
            team_id: Some("team-red"),
        }],
    )
    .await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let (status, body) = get(&application(&state), ADMIN_ROUTE, "sk-team-admin-token").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, "[]");
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn team_source_reads_a_seeded_team_and_falls_back_when_it_is_absent() {
    let fixture = database().await;
    seed_team(&fixture, "team-red", r#"{"guardrails":["g1"]}"#).await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let teams = DatabaseTeams {
        state: Arc::clone(&state),
        tasks: state.auth_key_lookup.tasks.clone(),
    };
    let found = teams
        .get("team-red")
        .await
        .expect("the seeded team read answers");
    let TeamLookup::Found(snapshot) = found else {
        panic!("the seeded team is a found snapshot");
    };
    let metadata = snapshot
        .metadata
        .as_ref()
        .expect("the team row carries metadata");
    assert!(metadata.0.contains_key("guardrails"));
    assert!(snapshot.object_permission.is_none());
    let absent = teams
        .get("team-absent")
        .await
        .expect("an HTTPException is a team response");
    let TeamLookup::HttpFailure = absent else {
        panic!("the missing team falls back to the token fields");
    };
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn team_source_reports_a_plain_failure_without_a_database() {
    let state = state_for(&config(None));
    let teams = DatabaseTeams {
        state: Arc::clone(&state),
        tasks: state.auth_key_lookup.tasks.clone(),
    };
    let error = teams
        .get("team-absent")
        .await
        .err()
        .expect("a missing database is a plain exception, not a team response");
    assert!(error.to_string().contains("No DB Connected"), "{error}");
}

fn replica_keys(pair: &ReplicaPair) -> InstalledKeys {
    let settings = config(Some(&pair.writer.options.url));
    let (executor, mut shared) = executor_and_shared(&settings, BTreeMap::new(), None);
    let stores = shared.routed_db.as_mut().unwrap();
    stores.reader = Arc::clone(&pair.stores.reader);
    InstalledKeys {
        state: Arc::new(ServerState::new(
            &settings,
            Arc::new(executor),
            Arc::new(shared),
        )),
    }
}

// LiteLLM's get_key_object reads prisma_client.db, so a key only the replica holds authenticates as its owner there until a probe marks the replica down
#[tokio::test]
async fn key_lookup_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    let replica_key = SeedKey {
        token: "sk-replica-token",
        user_id: "replica-owner",
        ..member_key()
    };
    seed(&pair.reader, &[replica_key]).await;
    let writer_key = SeedKey {
        token: "sk-writer-token",
        user_id: "writer-owner",
        ..member_key()
    };
    seed(&pair.writer, &[writer_key]).await;
    let keys = replica_keys(&pair);
    let replica = keys
        .authenticate("sk-replica-token")
        .await
        .expect("the replica key authenticates");
    assert_eq!(
        key_identity(&replica.auth).user_id.as_deref(),
        Some("replica-owner")
    );
    let stores = routed_stores(&keys.state).unwrap();
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let writer = keys
        .authenticate("sk-writer-token")
        .await
        .expect("the writer key authenticates once the replica is down");
    assert_eq!(
        key_identity(&writer.auth).user_id.as_deref(),
        Some("writer-owner")
    );
    pair.close().await;
}
