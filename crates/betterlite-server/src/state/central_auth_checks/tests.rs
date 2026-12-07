#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::central_auth_checks::fetch::{SlotFailure, TeamSlotFailure};
use betterlite_auth::central_auth_checks::input::{EndUserFetch, PreAuthMetadata as _, UserFetch};
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::CentralPorts;
use super::fetches::failure;
use crate::auth::auth_common_checks::ports::CoreMetadata;
use crate::routes::tests::{empty_config, state_for};

#[tokio::test]
async fn ports_build_without_a_database_and_answer_no_rows() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build without a database");
    let team = ports.fetches.team("team-1").await;
    assert!(matches!(team, Err(TeamSlotFailure::Lookup(_))));
    let user = ports
        .fetches
        .user(UserFetch {
            user_id: "user-1",
            upsert: false,
        })
        .await;
    assert!(matches!(user, Err(SlotFailure::Swallowed(_))));
    let project = ports.fetches.project("project-1").await;
    assert!(matches!(project, Ok(None)));
    let end_user = ports
        .fetches
        .end_user(EndUserFetch {
            end_user_id: "end-user-1",
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        })
        .await;
    assert!(matches!(end_user, Ok(None)));
    let spend = ports.fetches.global_spend("sk-token").await;
    assert!(matches!(spend, Ok(None)));
    assert!(ports.team_lookup.database.is_none());
    assert!(ports.member_checks.memberships.is_none());
}

// the production end-user port reads the request's id and, without a database, passes it through
#[tokio::test]
async fn end_user_port_reads_and_passes_the_request_id() {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .expect("the shared ports build without a database");
    let body: JsonObject =
        serde_json::from_str(r#"{"user": "from-body"}"#).expect("a request body");
    let headers = HeaderMap::new();
    assert_eq!(
        ports.end_users.raw_id(&body, &headers).as_deref(),
        Some("from-body")
    );
    let resolved = ports
        .end_users
        .resolve(Some("alice"), None)
        .await
        .expect("the end-user id resolves");
    assert_eq!(resolved.as_deref(), Some("alice"));
}

// dict(request.headers) decodes each value as latin-1, so a non-ASCII tag reaches the client tags
#[test]
fn header_tags_decode_latin1_values() {
    let metadata = CoreMetadata;
    let mut body: JsonObject = serde_json::from_str(r#"{"model": "m"}"#).expect("a request body");
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-litellm-tags",
        HeaderValue::from_bytes(b"jalape\xf1o, plain").expect("a non-ASCII header value"),
    );
    metadata.apply_header_tags(&mut body, &headers);
    let expected: JsonObject =
        serde_json::from_str(r#"{"metadata": {"tags": ["jalape\u00f1o", "plain"]}, "model": "m"}"#)
            .expect("the merged body");
    assert_eq!(body, expected);
}

// dict(request.headers) keeps the first value of a repeated header, as lowercased_headers does
#[test]
fn header_tags_keep_the_first_repeated_value() {
    let metadata = CoreMetadata;
    let mut body: JsonObject = serde_json::from_str(r#"{"model": "m"}"#).expect("a request body");
    let mut headers = HeaderMap::new();
    headers.append("x-litellm-tags", HeaderValue::from_static("first"));
    headers.append("x-litellm-tags", HeaderValue::from_static("second"));
    metadata.apply_header_tags(&mut body, &headers);
    let expected: JsonObject =
        serde_json::from_str(r#"{"metadata": {"tags": ["first"]}, "model": "m"}"#)
            .expect("the merged body");
    assert_eq!(body, expected);
}

#[tokio::test]
async fn fetch_failure_keeps_each_slot_variant() {
    let swallowed = failure("lookup failed".to_owned(), None, None);
    assert!(matches!(&swallowed, SlotFailure::Swallowed(text) if text == "lookup failed"));

    let http = failure("not found".to_owned(), None, Some(404_u16));
    let SlotFailure::Http(exception) = &http else {
        panic!("an HTTPException status maps to the HTTP slot");
    };
    assert_eq!(exception.message, "not found");
    assert_eq!(exception.code, "404");

    let raised = ProxyException::new(ProxyExceptionInit {
        message: "budget exceeded".to_owned(),
        error_type: "budget_exceeded".to_owned(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(429_i64),
        headers: BTreeMap::default(),
        openai_code: None,
        provider_specific_fields: BTreeMap::default(),
    });
    let answer = failure("ignored".to_owned(), Some(raised), Some(404));
    let SlotFailure::Raised(raised_exception) = &answer else {
        panic!("a raised exception wins over the HTTP status");
    };
    assert_eq!(raised_exception.message, "budget exceeded");

    let lookup = TeamSlotFailure::Lookup(Box::new(TeamLookupError::NoDatabase));
    assert!(matches!(lookup, TeamSlotFailure::Lookup(_)));
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["central-auth-checks-tests"])
        .url
        .map(SecretString::from);
    let statements =
        catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalogs provide statements");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a Postgres database fixture");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the fixture pool builds");
    (fixture, pool)
}

#[tokio::test]
async fn fetches_read_seeded_rows() {
    let (fixture, pool) = database().await;
    seed_rows(&pool).await;
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || Some(Arc::clone(&store)), &tasks)
        .expect("the shared ports build over the fixture store");
    assert_seeded_rows(&ports).await;
    assert!(ports.member_checks.memberships.is_some());
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}

// the end-user read only fetches a row the restricted registry matches, so the seed carries one restriction
async fn seed_rows(pool: &Pool) {
    let client = pool.get().await.expect("a fixture connection");
    client
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias") VALUES ('team-1', 'Team One');
        INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email") VALUES ('user-1', 'user@example.com');
        INSERT INTO "LiteLLM_EndUserTable" ("user_id", "alias", "blocked") VALUES ('end-user-1', 'End One', TRUE);
    "#,
        )
        .await
        .expect("the seeded rows insert");
}

async fn assert_seeded_rows(ports: &CentralPorts) {
    let team = ports
        .fetches
        .team("team-1")
        .await
        .expect("the team reads")
        .expect("the seeded team exists");
    assert_eq!(team.team.fields.base.team_id, "team-1");

    let user = ports
        .fetches
        .user(UserFetch {
            user_id: "user-1",
            upsert: false,
        })
        .await
        .expect("the user reads")
        .expect("the seeded user exists");
    assert_eq!(user.user_id, "user-1");

    let end_user = ports
        .fetches
        .end_user(EndUserFetch {
            end_user_id: "end-user-1",
            token_end_user_max_budget: None,
            key_end_user_budget_id: None,
        })
        .await
        .expect("the end user reads")
        .expect("the seeded end user exists");
    assert_eq!(end_user.user_id, "end-user-1");
}
