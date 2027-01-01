#![cfg(test)]

use std::collections::BTreeMap;
use std::slice;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_refresh::handle::{PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::auth::route_match::admit;
use crate::routes::tests::{ServingDatabase, router, state_for, state_over};
use crate::workflow_runs::models::{WorkflowEventRow, WorkflowMessageRow, WorkflowRunRow};

const MASTER_KEY: &str = "sk-master";
const ALICE: &str = "sk-workflow-alice";
const BOB: &str = "sk-workflow-bob";
const RUNS: &str = "/v1/workflows/runs";
const EVENTS: &str = "/v1/workflows/runs/run-1/events";
const MESSAGES: &str = "/v1/workflows/runs/run-1/messages";
const CREATE: &str = r#"{"workflow_type":"roi-audit","input":{"repo":"example/gateway"}}"#;
const GRANT: &str = r#"["/v1/workflows/*"]"#;
const STARTED: &str = r#"{"event_type":"step.started","step_name":"collect","data":{"pulls":3}}"#;
const WAITING: &str = r#"{"event_type":"hook.waiting","step_name":"approve"}"#;
const MESSAGE: &str = r#"{"role":"user","content":"start","session_id":"conversation-one"}"#;
const DELETE_ROWS: [(&str, u64); 3] = [
    (
        r#"DELETE FROM "LiteLLM_WorkflowMessage" WHERE "run_id" = $1"#,
        2,
    ),
    (
        r#"DELETE FROM "LiteLLM_WorkflowEvent" WHERE "run_id" = $1"#,
        2,
    ),
    (
        r#"DELETE FROM "LiteLLM_WorkflowRun" WHERE "run_id" = $1"#,
        1,
    ),
];

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Reply {
    status: StatusCode,
    body: String,
}

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

#[derive(Deserialize)]
struct ErrorReply {
    error: ErrorFields,
}

#[derive(Deserialize)]
struct ErrorFields {
    #[serde(rename = "type")]
    kind: String,
    param: String,
    code: String,
}

#[derive(Deserialize)]
struct RunList {
    runs: Vec<WorkflowRunRow>,
    count: usize,
}

#[derive(Deserialize)]
struct EventList {
    events: Vec<WorkflowEventRow>,
    count: usize,
}

#[derive(Deserialize)]
struct MessageList {
    messages: Vec<WorkflowMessageRow>,
    count: usize,
}

fn config(database: Option<&SecretString>) -> Config {
    let database_line = database.map_or_else(String::new, |url| {
        format!("  database_url: {}\n", url.expose_secret())
    });
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{database_line}"
    ))
    .unwrap()
}

// /key/update takes the background tracker and the hook slot that server::application layers on
fn keyed_application(settings: &Config, pool: &Arc<NativePool>, url: &SecretString) -> Router {
    let database = ServingDatabase::new(settings, Arc::clone(pool), url);
    let state = state_over(settings, database);
    let hooks = Arc::clone(&state.shared.python_hooks);
    router(state, Router::new(), Router::new())
        .layer(Extension(TaskTracker::new()))
        .layer(Extension(hooks))
}

async fn database() -> (PostgresFixture, Arc<NativePool>) {
    let url = Environment::parse_from(["workflows"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let transport = PoolTransport { max_size: Some(2) };
    let pool = NativePoolProvider
        .build(&fixture.options.url, Some(&transport))
        .unwrap();
    (fixture, Arc::new(pool))
}

async fn close(fixture: PostgresFixture, store: &PostgresStore) {
    store.pool.as_ref().unwrap().close();
    fixture.close_async().await.unwrap();
}

async fn send(app: &Router, method: Method, path: &str, key: Option<&str>, body: &str) -> Reply {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = key {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

fn success<Decoded>(reply: &Reply) -> Decoded
where
    Decoded: DeserializeOwned,
{
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

fn not_found(reply: &Reply, run_id: &str) {
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    let failure: Detail = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(failure.detail, format!("Run '{run_id}' not found"));
}

#[rstest]
#[case::create(Method::POST, RUNS, CREATE)]
#[case::list(Method::GET, RUNS, "")]
#[case::read(Method::GET, "/v1/workflows/runs/run-1", "")]
#[case::update(Method::PATCH, "/v1/workflows/runs/run-1", r#"{"status":"completed"}"#)]
#[case::append_event(Method::POST, EVENTS, STARTED)]
#[case::list_events(Method::GET, EVENTS, "")]
#[case::append_message(Method::POST, MESSAGES, MESSAGE)]
#[case::list_messages(Method::GET, MESSAGES, "")]
#[tokio::test]
async fn mounted_methods(#[case] method: Method, #[case] path: &str, #[case] body: &str) {
    admit(path, method.as_str()).unwrap();
    let app = router(state_for(&config(None)), Router::new(), Router::new());
    let anonymous = send(&app, method.clone(), path, None, body).await;
    assert_eq!(
        anonymous.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        anonymous.body
    );
    let refused: ErrorReply = serde_json::from_str(&anonymous.body).unwrap();
    assert_eq!(refused.error.kind, "auth_error");
    assert_eq!(refused.error.param, "None");
    assert_eq!(refused.error.code, "401");
    let reply = send(&app, method, path, Some(MASTER_KEY), body).await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        reply.body
    );
    let failure: Detail = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(
        failure.detail,
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

async fn seed_keys(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    for (token, user_id) in [(ALICE, "alice"), (BOB, "bob")] {
        client
            .execute(
                r#"INSERT INTO "LiteLLM_UserTable" ("user_id","user_role") VALUES ($1,'internal_user')"#,
                &[&user_id],
            )
            .await
            .unwrap();
        client
            .execute(
                r#"INSERT INTO "LiteLLM_VerificationToken" ("token","user_id","models") VALUES ($1,$2,'{}')"#,
                &[&hash_token(token), &user_id],
            )
            .await
            .unwrap();
    }
}

async fn grant_workflows(app: &Router, key: &str) {
    let body = format!(r#"{{"key":"{key}","allowed_routes":{GRANT}}}"#);
    let reply = send(app, Method::POST, "/key/update", Some(MASTER_KEY), &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

async fn stored_owner(store: &PostgresStore, run_id: &str) -> Option<String> {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT "created_by" FROM "LiteLLM_WorkflowRun" WHERE "run_id" = $1"#,
            &[&run_id],
        )
        .await
        .unwrap();
    row.get(0)
}

// Bob owns his own run and reaches none of Alice's, through reads, the update and both appends
async fn assert_foreign_refusal(app: &Router, run_id: &str) {
    let bob_run: WorkflowRunRow = success(&send(app, Method::POST, RUNS, Some(BOB), CREATE).await);
    let listed: RunList = success(&send(app, Method::GET, RUNS, Some(BOB), "").await);
    assert_eq!(listed.count, 1);
    assert_eq!(listed.runs, [bob_run]);
    let path = format!("{RUNS}/{run_id}");
    not_found(&send(app, Method::GET, &path, Some(BOB), "").await, run_id);
    let completed = r#"{"status":"completed"}"#;
    not_found(
        &send(app, Method::PATCH, &path, Some(BOB), completed).await,
        run_id,
    );
    let events = format!("{path}/events");
    not_found(
        &send(app, Method::POST, &events, Some(BOB), STARTED).await,
        run_id,
    );
    not_found(
        &send(app, Method::GET, &events, Some(BOB), "").await,
        run_id,
    );
    let messages = format!("{path}/messages");
    not_found(
        &send(app, Method::GET, &messages, Some(BOB), "").await,
        run_id,
    );
    not_found(
        &send(app, Method::POST, &messages, Some(BOB), MESSAGE).await,
        run_id,
    );
}

#[tokio::test]
async fn authenticated_principal() {
    let (fixture, pool) = database().await;
    let store = pool.store();
    seed_keys(&store).await;
    let app = keyed_application(
        &config(Some(&fixture.options.url)),
        &pool,
        &fixture.options.url,
    );
    grant_workflows(&app, ALICE).await;
    grant_workflows(&app, BOB).await;
    let alice_run: WorkflowRunRow =
        success(&send(&app, Method::POST, RUNS, Some(ALICE), CREATE).await);
    let owner = hash_token(ALICE);
    assert_eq!(alice_run.created_by.as_deref(), Some(owner.as_str()));
    assert_eq!(stored_owner(&store, &alice_run.run_id).await, Some(owner));
    let own = format!("{RUNS}/{}", alice_run.run_id);
    let read: WorkflowRunRow = success(&send(&app, Method::GET, &own, Some(ALICE), "").await);
    assert_eq!(read.run_id, alice_run.run_id);
    assert_foreign_refusal(&app, &alice_run.run_id).await;
    drop(app);
    close(fixture, &store).await;
}

struct History {
    events: [WorkflowEventRow; 2],
    messages: [WorkflowMessageRow; 2],
}

// two events and two messages interleaved, so each table numbers its own rows from zero
async fn append_history(app: &Router, run_id: &str) -> History {
    let events = format!("{RUNS}/{run_id}/events");
    let messages = format!("{RUNS}/{run_id}/messages");
    let started: WorkflowEventRow =
        success(&send(app, Method::POST, &events, Some(MASTER_KEY), STARTED).await);
    let path = format!("{RUNS}/{run_id}");
    let active: WorkflowRunRow =
        success(&send(app, Method::GET, &path, Some(MASTER_KEY), "").await);
    assert_eq!(active.status, "running");
    assert_eq!(active.events.as_deref(), Some(slice::from_ref(&started)));
    let first: WorkflowMessageRow =
        success(&send(app, Method::POST, &messages, Some(MASTER_KEY), MESSAGE).await);
    let waiting: WorkflowEventRow =
        success(&send(app, Method::POST, &events, Some(MASTER_KEY), WAITING).await);
    let reply = r#"{"role":"assistant","content":"waiting for approval"}"#;
    let second: WorkflowMessageRow =
        success(&send(app, Method::POST, &messages, Some(MASTER_KEY), reply).await);
    History {
        events: [started, waiting],
        messages: [first, second],
    }
}

fn assert_assignments(history: &History, run_id: &str) {
    let [started, waiting] = &history.events;
    let [first, second] = &history.messages;
    assert_eq!(
        [started.sequence_number, waiting.sequence_number],
        [0_i32, 1_i32]
    );
    assert_eq!(
        [first.sequence_number, second.sequence_number],
        [0_i32, 1_i32]
    );
    assert_eq!(first.session_id.as_deref(), Some("conversation-one"));
    assert_ne!(started.event_id, waiting.event_id);
    assert_ne!(first.message_id, second.message_id);
    assert_eq!(started.run_id, run_id);
    assert_eq!(waiting.run_id, run_id);
    assert_eq!(first.run_id, run_id);
    assert_eq!(second.run_id, run_id);
}

async fn assert_history(app: &Router, created: &WorkflowRunRow, history: &History) {
    let path = format!("{RUNS}/{}", created.run_id);
    let run: WorkflowRunRow = success(&send(app, Method::GET, &path, Some(MASTER_KEY), "").await);
    assert_eq!(run.run_id, created.run_id);
    assert_eq!(run.session_id, created.session_id);
    assert_eq!(run.status, "paused");
    let [_, latest] = &history.events;
    assert_eq!(run.events.as_deref(), Some(slice::from_ref(latest)));
    let events_path = format!("{path}/events");
    let events: EventList =
        success(&send(app, Method::GET, &events_path, Some(MASTER_KEY), "").await);
    assert_eq!(events.count, 2);
    assert_eq!(events.events, history.events);
    let messages_path = format!("{path}/messages");
    let messages: MessageList =
        success(&send(app, Method::GET, &messages_path, Some(MASTER_KEY), "").await);
    assert_eq!(messages.count, 2);
    assert_eq!(messages.messages, history.messages);
}

async fn assert_completion(app: &Router, created: &WorkflowRunRow) {
    let path = format!("{RUNS}/{}", created.run_id);
    let update = r#"{"status":"completed","output":{"saved":true},"metadata":{"reviewed":true}}"#;
    let completed: WorkflowRunRow =
        success(&send(app, Method::PATCH, &path, Some(MASTER_KEY), update).await);
    assert_eq!(completed.run_id, created.run_id);
    assert_eq!(completed.session_id, created.session_id);
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.input, created.input);
    assert!(completed.output.is_some());
    assert!(completed.metadata.is_some());
    let filtered = format!("{RUNS}?status=running,completed&workflow_type=roi-audit");
    let listed: RunList = success(&send(app, Method::GET, &filtered, Some(MASTER_KEY), "").await);
    assert_eq!(listed.count, 1);
    assert_eq!(listed.runs, [completed]);
}

async fn delete_run(store: &PostgresStore, run_id: &str) {
    let client = store.session().await.unwrap();
    for (statement, expected) in DELETE_ROWS {
        let deleted = client.execute(statement, &[&run_id]).await.unwrap();
        assert_eq!(deleted, expected);
    }
}

#[tokio::test]
async fn shared_repositories() {
    let (fixture, pool) = database().await;
    let store = pool.store();
    let app = keyed_application(&config(None), &pool, &fixture.options.url);
    let run: WorkflowRunRow =
        success(&send(&app, Method::POST, RUNS, Some(MASTER_KEY), CREATE).await);
    assert_eq!(run.status, "pending");
    assert_ne!(run.run_id, run.session_id);
    let history = append_history(&app, &run.run_id).await;
    assert_assignments(&history, &run.run_id);
    drop(app);
    let reader = keyed_application(&config(None), &pool, &fixture.options.url);
    assert_history(&reader, &run, &history).await;
    assert_completion(&reader, &run).await;
    // the reads come from the fixture rows only: once they are gone, the run is gone
    delete_run(&store, &run.run_id).await;
    let path = format!("{RUNS}/{}", run.run_id);
    not_found(
        &send(&reader, Method::GET, &path, Some(MASTER_KEY), "").await,
        &run.run_id,
    );
    let events = format!("{path}/events");
    not_found(
        &send(&reader, Method::GET, &events, Some(MASTER_KEY), "").await,
        &run.run_id,
    );
    let messages = format!("{path}/messages");
    not_found(
        &send(&reader, Method::GET, &messages, Some(MASTER_KEY), "").await,
        &run.run_id,
    );
    drop(reader);
    close(fixture, &store).await;
}
