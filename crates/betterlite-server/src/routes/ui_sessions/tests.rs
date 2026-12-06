#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::header::SET_COOKIE;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::password_policy::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_availability::projection::ServiceUnavailable;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::AuditLogRepository as _;
use betterlite_server_base::audit_events::sink::{AuditRepositoryError, ObjectAuditLog};
use betterlite_server_management::password_policy::error::PasswordError;
use betterlite_server_management::ui_sessions::error::{StoreError, UiSessionError};
use betterlite_server_management::ui_sessions::logout::clear_session_cookie;
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, UiSessionAudit, UiSessionRows, UserPasswords,
};
use chrono::Utc;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use serde::Serialize;
use tower::ServiceExt as _;

use super::error;
use super::flow::{SessionCall, change_password, invoke};
use super::state::UiSessionState;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{empty_config, state_for};

struct EmptyPasswords;

#[async_trait]
impl UserPasswords for EmptyPasswords {
    async fn stored_password(&self, _user_id: &str) -> Result<Option<String>, UiSessionError> {
        Ok(None)
    }

    async fn write_password(&self, _user_id: &str, _hash: &str) -> Result<(), UiSessionError> {
        Ok(())
    }
}

struct EmptyRows;

#[async_trait]
impl UiSessionRows for EmptyRows {
    async fn sessions_for_user(
        &self,
        _user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
        Ok(Vec::new())
    }

    async fn find_session(
        &self,
        _hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        Ok(None)
    }

    async fn delete_sessions(&self, _hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        Ok(())
    }
}

struct AcceptingArchive;

#[async_trait]
impl SessionArchive for AcceptingArchive {
    async fn archive(
        &self,
        _rows: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        _litellm_changed_by: Option<&str>,
    ) -> Result<(), UiSessionError> {
        Ok(())
    }
}

struct TrivialHasher;

#[async_trait]
impl PasswordHashing for TrivialHasher {
    async fn hash_password(&self, _password: &SecretString) -> Result<String, UiSessionError> {
        Ok("scrypt:test".to_owned())
    }

    async fn verify_password(&self, _password: &SecretString, _stored: &str) -> bool {
        true
    }
}

struct PassBreach;

#[async_trait]
impl BreachScreening for PassBreach {
    async fn validate_password_not_breached(
        &self,
        _password: &SecretString,
    ) -> Result<(), PasswordError> {
        Ok(())
    }
}

struct IgnoringAudit;

#[async_trait]
impl UiSessionAudit for IgnoringAudit {
    async fn create_object_audit_log(&self, _entry: ObjectAuditLog<'_>) {}
}

#[derive(Serialize)]
struct AuthFields<'fields> {
    user_id: Option<&'fields str>,
    team_id: &'fields str,
    token: Option<&'fields str>,
    metadata: AuthMetadata,
}

#[derive(Serialize)]
struct AuthMetadata {
    login_method: &'static str,
}

fn caller(team_id: &str, user_id: Option<&str>, token: Option<&str>) -> UserAPIKeyAuth {
    let fields = AuthFields {
        user_id,
        team_id,
        token,
        metadata: AuthMetadata {
            login_method: "username_password",
        },
    };
    let value = serde_json::to_value(fields).unwrap();
    let dict: BTreeMap<String, JsonData> = serde_json::from_value(value).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(dict)).unwrap()
}

fn context(caller: &UserAPIKeyAuth) -> AuthContext {
    let principal = principal_from_key(
        caller,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: Some("session"),
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    );
    AuthContext { principal }
}

fn state() -> UiSessionState {
    UiSessionState {
        passwords: Some(Arc::new(EmptyPasswords)),
        rows: Some(Arc::new(EmptyRows)),
        archive: Some(Arc::new(AcceptingArchive)),
        hasher: Arc::new(TrivialHasher),
        policy: Settings::default(),
        breach: Arc::new(PassBreach),
        audit: Arc::new(IgnoringAudit),
    }
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn logout_cookie_defaults() {
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let sessions = state();
    let before = Utc::now();
    let response = invoke(&sessions, &context(&caller), SessionCall::Logout).await;
    let after = Utc::now();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = response
        .headers()
        .get(SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let expected = [clear_session_cookie(before), clear_session_cookie(after)];
    assert!(
        expected.iter().any(|cookie| cookie == sent),
        "the cookie expires at the request time: {sent}"
    );
    assert_eq!(
        body_text(response).await,
        r#"{"message":"Session already revoked."}"#
    );
}

#[tokio::test]
async fn logout_revoked_bearer_auth_failure() {
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let mut context = context(&caller);
    context.principal.source_key = SourceKey(None);
    let sessions = state();
    let response = invoke(&sessions, &context, SessionCall::Logout).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers().get(SET_COOKIE).is_none());
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Only UI session tokens can be revoked through this endpoint."}}"#
    );
}

// LiteLLM's database check answers before the session kind, so a JWT caller without a key record gets the 500 detail body, not the 403.
#[tokio::test]
async fn missing_database_precedes_the_key_record() {
    let database_detail = r#"{"detail":{"error":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#;
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let mut context = context(&caller);
    context.principal.source_key = SourceKey(None);
    let mut sessions = state();
    sessions.passwords = None;
    sessions.rows = None;
    sessions.archive = None;
    let logout = invoke(&sessions, &context, SessionCall::Logout).await;
    assert_eq!(logout.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(logout.headers().get(SET_COOKIE).is_none());
    assert_eq!(body_text(logout).await, database_detail);
    let change = change_password(
        State(Arc::new(sessions)),
        Extension(context),
        Bytes::from_static(br#"{"current_password": "old", "new_password": "new"}"#),
    )
    .await;
    assert_eq!(change.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(change).await, database_detail);
}

#[tokio::test]
async fn change_without_database_detail() {
    let mut state = state();
    state.passwords = None;
    state.rows = None;
    state.archive = None;
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let response = change_password(
        State(Arc::new(state)),
        Extension(context(&caller)),
        Bytes::from_static(br#"{"current_password": "old", "new_password": "new"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#
    );
}

#[tokio::test]
async fn change_malformed_body_schema() {
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let response = change_password(
        State(Arc::new(state())),
        Extension(context(&caller)),
        Bytes::from_static(b"{"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":[{"type":"json_invalid","loc":["body"],"msg":"JSON decode error"}]}"#
    );
}

#[tokio::test]
async fn store_failure_internal_envelope() {
    let response = error::response(&UiSessionError::from(StoreError::without_source(
        "user read",
    )));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn unavailable_envelope_keeps_classification() {
    let unavailable = ServiceUnavailable {
        status: 503,
        error_type: "no_db_connection",
        param: "None",
        code: "503",
        message: "database unavailable".to_owned(),
    };
    let failure =
        UiSessionError::from(StoreError::without_source("user read").with_unavailable(unavailable));
    let response = error::response(&failure);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_text(response).await,
        r#"{"error":{"message":"database unavailable","type":"no_db_connection","param":"None","code":"503"}}"#
    );
}

// The owned router mounts both endpoints without a database, so each answers its own error rather than axum's 404.
#[tokio::test]
async fn owned_endpoints_are_registered() {
    let config = empty_config();
    let server = state_for(&config);
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let application = super::routes(&server).layer(Extension(context(&caller)));
    let logout = application
        .clone()
        .oneshot(
            Request::post("/session/logout")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let change = application
        .oneshot(
            Request::post("/user/password/change")
                .body(Body::from(
                    r#"{"current_password": "old", "new_password": "new"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(change.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

// An empty environment still builds the HIBP client, and the policy flag decides whether it checks.
#[test]
fn breach_checker_is_built_from_the_environment() {
    let disabled = super::state::breach_checker(&BTreeMap::new(), false)
        .expect("an empty environment resolves to a client");
    assert!(!disabled.enabled);
    let enabled = super::state::breach_checker(&BTreeMap::new(), true)
        .expect("an empty environment resolves to a client");
    assert!(enabled.enabled);
}

// The audit repository follows the writer store resolved at startup: absent before a database connects, present after.
#[tokio::test]
async fn lazy_audit_repository_follows_the_writer_store() {
    let without_db = super::state::LazyAuditRepository { store: None };
    assert!(!without_db.available());
    let record = AuditLogRecord {
        id: "audit-1".to_owned(),
        updated_at: Utc::now().fixed_offset(),
        changed_by: None,
        changed_by_api_key: None,
        action: AuditAction::Updated,
        table_name: AuditTable::User,
        object_id: "u1".to_owned(),
        before_value: None,
        updated_values: None,
    };
    assert!(matches!(
        without_db.insert_audit_log(&record).await,
        Err(AuditRepositoryError::Unavailable)
    ));
    let config: tokio_postgres::Config = "postgresql://postgres:postgres@127.0.0.1:1/postgres"
        .parse()
        .unwrap();
    let pool = Pool::builder(Manager::new(config, tokio_postgres::NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let with_db = super::state::LazyAuditRepository {
        store: Some(PostgresStore { pool: Some(pool) }),
    };
    assert!(with_db.available());
}
