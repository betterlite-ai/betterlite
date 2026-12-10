#![cfg(test)]

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use secrecy::SecretString;

use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{empty_config, state_for};

use super::delete_users;
use super::engine::build;
use super::source_key_of;

fn caller_context(source: UserAPIKeyAuth) -> AuthContext {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key","user":{"id":"caller-user"}}"#,
    )
    .expect("the test principal");
    principal.source_key = SourceKey(Some(source));
    AuthContext { principal }
}

fn identity(key: &str, role: UserRole) -> UserAPIKeyAuth {
    let secret = SecretString::from(String::from(key));
    constructed_identity(Some(&secret), Some(role), None).expect("the constructed token")
}

#[tokio::test]
async fn missing_caller_is_unauthorized() {
    let state = state_for(&empty_config());
    let engine = Arc::new(build(&state));
    let response = Box::pin(delete_users(
        State(engine),
        None,
        None,
        HeaderMap::new(),
        Bytes::new(),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// the caller's principal carries the key its auth pipeline resolved, and it wins over the token extension
#[test]
fn the_caller_principal_is_the_source_key() {
    let caller = identity("sk-caller", UserRole::InternalUser);
    let presented = identity("sk-presented", UserRole::ProxyAdmin);
    let source_key = source_key_of(
        Some(Extension(caller_context(caller.clone()))),
        Some(Extension(presented)),
    )
    .expect("a caller is a source key");
    assert_eq!(
        serde_json::to_string(&source_key.0).expect("the source key is JSON"),
        serde_json::to_string(&Some(caller)).expect("the caller token is JSON")
    );
}

// the dev-mode identity reaches the endpoint through the token the auth pipeline inserts
#[test]
fn the_dev_mode_token_is_the_source_key() {
    let token = identity("sk-dev", UserRole::InternalUser);
    let source_key =
        source_key_of(None, Some(Extension(token.clone()))).expect("the token is a source key");
    assert_eq!(
        serde_json::to_string(&source_key.0).expect("the source key is JSON"),
        serde_json::to_string(&Some(token)).expect("the token is JSON")
    );
}

#[test]
fn no_caller_and_no_token_is_no_source_key() {
    assert!(source_key_of(None, None).is_none());
}
