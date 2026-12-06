#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::http::header::SET_COOKIE;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::password_policy::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_availability::projection::ServiceUnavailable;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use betterlite_server_management::password_policy::error::PasswordError;
use betterlite_server_management::ui_sessions::error::{StoreError, UiSessionError};
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, UiSessionAudit, UiSessionRows, UserPasswords,
};
use secrecy::SecretString;
use serde_json::json;

use super::error;
use super::flow::{change_password, logout};
use super::state::UiSessionState;
use crate::auth::auth_identity::AuthContext;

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
    async fn hash(&self, _password: &SecretString) -> Result<String, UiSessionError> {
        Ok("scrypt:test".to_owned())
    }

    async fn verify(&self, _password: &SecretString, _stored: &str) -> bool {
        true
    }
}

struct PassBreach;

#[async_trait]
impl BreachScreening for PassBreach {
    async fn validate_not_breached(&self, _password: &SecretString) -> Result<(), PasswordError> {
        Ok(())
    }
}

struct IgnoringAudit;

#[async_trait]
impl UiSessionAudit for IgnoringAudit {
    async fn create_object_audit_log(&self, _entry: ObjectAuditLog<'_>) {}
}

fn caller(team_id: &str, user_id: Option<&str>, token: Option<&str>) -> UserAPIKeyAuth {
    let fields = json!({
        "user_id": user_id,
        "team_id": team_id,
        "token": token,
        "metadata": {"login_method": "username_password"},
    });
    let dict: BTreeMap<String, JsonData> = serde_json::from_value(fields).unwrap();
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

async fn body_text(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn logout_cookie_defaults() {
    let caller = caller("litellm-dashboard", Some("u1"), Some("hashed-token"));
    let response = logout(State(Arc::new(state())), Extension(context(&caller))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(SET_COOKIE)
            .and_then(|value| value.to_str().ok()),
        Some("token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax")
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
    let response = logout(State(Arc::new(state())), Extension(context)).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.headers().get(SET_COOKIE).is_none());
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Only UI session tokens can be revoked through this endpoint."}}"#
    );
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
        axum::body::Bytes::from_static(br#"{"current_password": "old", "new_password": "new"}"#),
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
        axum::body::Bytes::from_static(b"{"),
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
    let response = error::response(UiSessionError::Store(StoreError::without_source(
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
    let failure = UiSessionError::Store(
        StoreError::without_source("user read").with_unavailable(unavailable),
    );
    let response = error::response(failure);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_text(response).await,
        r#"{"error":{"message":"database unavailable","type":"no_db_connection","param":"None","code":"503"}}"#
    );
}
