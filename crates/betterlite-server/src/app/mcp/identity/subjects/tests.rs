#![cfg(test)]

use std::sync::{Arc, Weak};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use betterlite_auth::oauth_tokens::transport::TOKEN_INFO_TIMEOUT;
use betterlite_mcp::oauth_identity_binding::{
    ActiveUserEmail as _, JsonGet as _, UserCredentialStore as _,
};
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_mcp::mcp::active_subjects::{
    ActiveSubjectSettings, ActiveSubjects, IdentityLookup, SubjectReadError, SubjectStore as _,
    UserRowSource,
};
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{ServerSubjects, StoredCredentials, SubjectEmails};
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::refused_port;
use crate::state::ServerState;

const DOCUMENT: &str = r#"{"keys": []}"#;

async fn issuer(tasks: &mut JoinSet<()>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/jwks", get(|| async { (StatusCode::OK, DOCUMENT) }))
        .route(
            "/missing",
            get(|| async { (StatusCode::NOT_FOUND, DOCUMENT) }),
        )
        .route("/text", get(|| async { (StatusCode::OK, "<html>") }));
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

// the identity's own JWKS client: the proxy's HTTP pool with the Oauth2Check timeout
fn jwks_client() -> UpstreamOauthClient {
    UpstreamOauthClient {
        client: state_for(&empty_config()).shared.http.clone(),
        deadline: TOKEN_INFO_TIMEOUT,
    }
}

fn subjects_of(state: Weak<ServerState>) -> ServerSubjects {
    ServerSubjects {
        state,
        database: None,
        clock: Arc::new(SystemWallClock),
    }
}

#[tokio::test]
async fn get_json_reads_a_json_document() {
    let mut tasks = JoinSet::new();
    let base = issuer(&mut tasks).await;
    let document = jwks_client()
        .get_json(&format!("{base}/jwks"))
        .await
        .unwrap();
    assert_eq!(serde_json::to_string(&document).unwrap(), r#"{"keys":[]}"#);
}

#[rstest]
#[case::status("/missing", "Client error '404 Not Found' for url '")]
#[case::not_json("/text", "expected value")]
#[tokio::test]
async fn get_json_fails_with_the_cause_as_its_text(#[case] path: &str, #[case] cause: &str) {
    let mut tasks = JoinSet::new();
    let base = issuer(&mut tasks).await;
    let error = jwks_client()
        .get_json(&format!("{base}{path}"))
        .await
        .unwrap_err();
    assert!(error.message.starts_with(cause), "{}", error.message);
}

#[tokio::test]
async fn get_json_fails_on_a_refused_connection() {
    let refused = refused_port();
    let url = format!("http://{}/jwks", refused.address);
    jwks_client().get_json(&url).await.unwrap_err();
}

#[tokio::test]
async fn stored_credentials_without_a_database_have_no_credential() {
    let credentials = StoredCredentials { table: None };
    let found = credentials.oauth_credential("user-1", "srv-1").await;
    assert!(found.unwrap().is_none());
}

#[rstest]
#[case::no_database(true)]
#[case::server_gone(false)]
#[tokio::test]
async fn server_subjects_without_their_slots_read_as_unavailable(#[case] live_server: bool) {
    let state = state_for(&empty_config());
    let held = if live_server {
        Arc::downgrade(&state)
    } else {
        Weak::new()
    };
    let subjects = subjects_of(held);
    assert!(!subjects.has_database());
    assert_eq!(
        subjects.key_by_hash("hashed").await.unwrap_err(),
        SubjectReadError::Unavailable
    );
    assert_eq!(
        subjects
            .user_by_id("user-1", UserRowSource::Cache)
            .await
            .unwrap_err(),
        SubjectReadError::Unavailable
    );
    assert_eq!(
        subjects.identity_by_hash("hashed").await,
        IdentityLookup::Faulted
    );
    assert!(
        subjects
            .team_details(&["team-1".to_owned()])
            .await
            .is_none()
    );
}

#[tokio::test]
async fn an_active_user_email_is_none_when_the_user_cannot_be_read() {
    let state = state_for(&empty_config());
    let emails = SubjectEmails {
        subjects: Arc::new(ActiveSubjects {
            store: subjects_of(Arc::downgrade(&state)),
            settings: ActiveSubjectSettings::default(),
            secret: None,
            clock: Arc::new(SystemWallClock),
            nonces: Arc::new(OsNonces),
        }),
    };
    assert!(emails.active_user_email("user-1").await.is_none());
}
