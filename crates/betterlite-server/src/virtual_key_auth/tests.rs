#![cfg(test)]

mod admission;
mod exemptions;
mod http;
mod internal;
mod oracle_adapter;
mod principal;
mod scopes;
pub(super) mod support;
mod websocket;

use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;
use crate::state::auth_key_validation::Installed;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

struct Resolver;
#[async_trait]
impl MasterKeyResolver for Resolver {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        Ok(UserAPIKeyAuth::construct(AuthInput::Dict(
            serde_json::from_str(
                r#"{"token":"stored-hash","user_id":"user-1","user_model_max_budget":{"stale":1}}"#,
            )
            .unwrap(),
        ))
        .unwrap())
    }
}

struct Users;
#[async_trait]
impl UserCache for Users {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(Some(serde_json::from_str(r#"{"user_id":"user-1","metadata":{"scim_active":false},"model_max_budget":{"live":10}}"#).unwrap()))
    }
    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}
struct Reset;
impl BudgetResetCalculator for Reset {
    fn reset_time(&self, _duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("authentication must not reset a budget"))
    }
}

#[derive(Debug, Deserialize)]
struct ObservedIdentity {
    user_id: Option<String>,
    user_model_max_budget: Option<BTreeMap<String, i64>>,
}
#[derive(Default)]
struct Hook(Mutex<Vec<ObservedIdentity>>);
#[async_trait]
impl AuthFailureHook for Hook {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let identity = serde_json::from_slice(&serde_json::to_vec(call.identity).unwrap()).unwrap();
        self.0.lock().unwrap().push(identity);
        Ok(None)
    }
}
async fn downstream(Extension(called): Extension<Arc<AtomicBool>>) {
    called.store(true, Ordering::SeqCst);
}

fn state_with_user_budgets() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master")
    .unwrap();
    let mut state = state_for(&config);
    Arc::get_mut(&mut state)
        .unwrap()
        .auth_key_validation
        .has_database = true;
    *state.master_database_auth.resolver.lock().unwrap() = Some(Arc::new(Resolver));
    *state.auth_key_validation.users.lock().unwrap() = Installed::Ready(Arc::new(UserLookup {
        cache: Arc::new(Users),
        store: None,
        cadence: Arc::new(Cadence::new(100_usize, Arc::new(WallClock))),
        db_cache_expiry: 5_i64,
        budget_reset: Arc::new(Reset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }));
    state
}

#[tokio::test]
async fn builder_errors_keep_resolved_identity() {
    let state = state_with_user_budgets();
    let hook = Arc::new(Hook::default());
    *state.auth_errors.hook.lock().unwrap() = Some(Arc::<Hook>::clone(&hook));
    let called = Arc::new(AtomicBool::new(false));
    let application = routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route("/v1/chat/completions", post(downstream)),
        Router::new(),
    )
    .layer(Extension(Arc::clone(&called)));
    let request = Request::post("/v1/chat/completions")
        .header("authorization", "Bearer sk-user")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"test"}"#))
        .unwrap();
    assert_eq!(
        application.oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(!called.load(Ordering::SeqCst));
    let seen = hook.0.lock().unwrap();
    assert_eq!(seen.len(), 1_usize);
    let identity = seen.first().unwrap();
    assert_eq!(identity.user_id.as_deref(), Some("user-1"));
    assert_eq!(
        identity.user_model_max_budget,
        Some(BTreeMap::from([("live".to_owned(), 10_i64)]))
    );
    drop(seen);
}
