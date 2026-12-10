#![cfg(test)]

mod adapters;
mod creation;
mod deletion;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::state::ServerState;
use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::master_key_context;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls, connect};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::routes;
use crate::routes::tests::state_for;
use crate::state::auth_key_lookup::Slot;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn bulk_delete_evicts_live_auth_cache() {
    let (fixture, client, connections) = database().await;
    let token = "sk-bulk-user-test-token";
    let hash = seed_target(&client, token).await;
    let state = application(&fixture);
    assert!(state.auth_key_lookup.invalidation.get().is_none());
    let auth = Slot::install(&state).await.unwrap();
    assert_eq!(
        key_identity(&auth.authenticate(token).await.unwrap().auth)
            .user_id
            .as_deref(),
        Some("target")
    );
    let first = state.auth_key_lookup.invalidation.get().unwrap();
    let second = state.auth_key_lookup.invalidation.get().unwrap();
    assert!(Arc::ptr_eq(first, second));
    let response = request(&state, r#"{"user_ids":["target"]}"#, None, None).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"success\":true"));
    assert!(auth.authenticate(token).await.is_err());
    state
        .identity_store
        .store()
        .unwrap()
        .resolve(&hash)
        .await
        .unwrap_err();
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn cancelled_install_retries_into_the_live_invalidation() {
    let (fixture, client, connections) = database().await;
    let token = "sk-bulk-user-cancelled-token";
    let hash = seed_target(&client, token).await;
    let state = application(&fixture);
    cancel_pending_install(&state).await;
    let published = Arc::clone(state.auth_key_lookup.invalidation.get().unwrap());
    let auth = Slot::install(&state).await.unwrap();
    assert!(Arc::ptr_eq(
        &published,
        state.auth_key_lookup.invalidation.get().unwrap()
    ));
    let identity = auth.authenticate(token).await.unwrap();
    assert_eq!(
        key_identity(&identity.auth).user_id.as_deref(),
        Some("target")
    );
    let registry = state.identity_store.store().unwrap();
    registry.resolve(&hash).await.unwrap();
    let response = request(&state, r#"{"user_ids":["target"]}"#, None, None).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(auth.authenticate(token).await.is_err());
    registry.resolve(&hash).await.unwrap_err();
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

// Holds the publishing lock so composition stays pending until the install caller is cancelled.
async fn cancel_pending_install(state: &Arc<ServerState>) {
    let (held, holding) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let holder_state = Arc::clone(state);
    let holder = state.auth_key_lookup.tasks.spawn_blocking(move || {
        let _publishing = holder_state.auth_key_lookup.publishing.lock().unwrap();
        held.send(()).unwrap();
        released.blocking_recv().unwrap_err();
    });
    holding.await.unwrap();
    assert!(
        timeout(Duration::from_millis(100), Slot::install(state))
            .await
            .is_err()
    );
    drop(release);
    holder.await.unwrap();
    state.auth_key_lookup.tasks.close();
    timeout(Duration::from_secs(30), state.auth_key_lookup.tasks.wait())
        .await
        .expect("the cancelled composition did not finish");
}

async fn seed_target(client: &Client, token: &str) -> String {
    let hash = hash_token(token);
    client.execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('target','internal_user')"#, &[]).await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_VerificationToken" (token,user_id,models) VALUES ($1,'target','{}')"#, &[&hash]).await.unwrap();
    hash
}

#[tokio::test]
async fn configured_audit_callbacks_are_rejected() {
    let (fixture, client, connections) = database().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: master\n  database_url: {}\nlitellm_settings:\n  audit_log_callbacks:\n    - otel\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let state = state_for(&config);
    let response = request(&state, r#"{"user_ids":["target"]}"#, None, None).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body.contains("urn:litellm:error:internal-server-error"),
        "{body}"
    );
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

async fn database() -> (PostgresFixture, Client, JoinSet<()>) {
    let url = Environment::parse_from(["bulk-user-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let (client, connection) = connect(fixture.options.url.expose_secret(), NoTls)
        .await
        .unwrap();
    let mut connections = JoinSet::new();
    connections.spawn(async move {
        connection.await.unwrap();
    });
    (fixture, client, connections)
}

fn application(fixture: &PostgresFixture) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: master\n  database_url: {}\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    state_for(&config)
}

async fn request(
    state: &Arc<ServerState>,
    payload: &str,
    auth: Option<AuthContext>,
    changed_by: Option<&str>,
) -> Response {
    let master = SecretString::from("master");
    let caller =
        auth.unwrap_or_else(|| master_key_context(Some(&master), &master).unwrap().unwrap());
    let app = routes(state)
        .layer(Extension(caller))
        .layer(Extension(TaskTracker::new()));
    let mut request = Request::post("/management/v1/users/bulk_delete");
    if let Some(actor) = changed_by {
        request = request.header("litellm-changed-by", actor);
    }
    app.oneshot(request.body(Body::from(payload.to_owned())).unwrap())
        .await
        .unwrap()
}
