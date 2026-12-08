#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use super::session;
use crate::auth::auth_identity::credential_stages::{CredentialStage, stage_input};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageInput, dispatch, prefetch_stage,
};
use crate::routes;
use crate::routes::tests::state_for;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const MODEL_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";

// A cache miss has no resolved token, so the only answer the slot derives is the constant-time master comparison.
#[test]
fn cached_session_miss_constant_time_master() {
    let master = SecretString::from("sk-master".to_owned());
    let same = SecretString::from("sk-master".to_owned());
    let other = SecretString::from("sk-masteR".to_owned());
    let empty = SecretString::from(String::new());
    assert!(session(Some(&same), Some(&master)));
    assert!(!session(Some(&other), Some(&master)));
    assert!(!session(Some(&empty), Some(&master)));
    assert!(!session(None, Some(&master)));
    assert!(!session(Some(&same), None));
    assert!(!session(None, None));
}

fn config(source: &str, variables: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let Ok(context) = dispatch(
        AuthBackend::MasterKey,
        &StageInput::MasterKey(Some(master_key.clone())),
        master_key,
    ) else {
        panic!("the master key stage authenticates");
    };
    context
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::Credential(CredentialStage::CachedSessions)));
    // the pinned settings reach the state slot the stage reads
    let configured = config(
        "general_settings:\n  master_key: secret-master-key\nlitellm_settings:\n  max_end_user_budget_id: budget-global\n",
        &[("EXPERIMENTAL_UI_LOGIN", "false")],
    );
    let state = state_for(&configured);
    assert!(!state.auth_cached_sessions.ui_login);
    assert!(!state.auth_cached_sessions.database);
    assert_eq!(state.auth_cached_sessions.minimum_custom_key_length, 16);
    assert_eq!(
        state.auth_cached_sessions.max_end_user_budget_id.as_deref(),
        Some("budget-global")
    );

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let caller = master_context(&master_key);
    let presented = SecretString::from(MASTER_KEY.to_owned());
    let request = Request::post(MODEL_ROUTE)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", presented.expose_secret()),
        )
        .body(Body::empty())
        .expect("the request builds");
    let staged = stage_input(
        CredentialStage::CachedSessions,
        &request,
        Some(&caller),
        None,
    )
    .expect("the production stage builds its input");
    let ready = prefetch_stage(staged).await.expect("the stage prefetches");
    let Ok(context) = dispatch(
        AuthBackend::Credential(CredentialStage::CachedSessions),
        &ready,
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production cached-session stage");
    };
    assert_eq!(context.principal.subject, caller.principal.subject);
}

struct ExpiredAdmin(JsonData);

#[async_trait]
impl CustomAuth for ExpiredAdmin {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        Ok(self.0.clone())
    }
}

fn expired_admin() -> JsonData {
    JsonData::Object(
        [
            ("token", JsonData::String("sk-expired".to_owned())),
            ("user_role", JsonData::String("proxy_admin".to_owned())),
            (
                "expires",
                JsonData::String("2020-01-01T00:00:00Z".to_owned()),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect(),
    )
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

#[tokio::test]
async fn failure_stops_downstream() {
    // custom auth tokens enter the stage loop when common checks are on, so the parked caller is an expired proxy admin
    let configured = config(
        "general_settings:\n  master_key: secret-master-key\n  custom_auth_run_common_checks: true\n",
        &[("MINIMUM_CUSTOM_KEY_LENGTH", "20")],
    );
    let mut state = state_for(&configured);
    assert_eq!(state.auth_cached_sessions.minimum_custom_key_length, 20);
    let port: Arc<dyn CustomAuth> = Arc::new(ExpiredAdmin(expired_admin()));
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let reached = Arc::new(AtomicBool::new(false));
    let application = routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    );
    // 17 characters clear the default minimum of 16 but fall below the configured minimum of 20
    let mut request = Request::post(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer sk-0123456789abcd")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&reached));
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert!(text.contains("\"type\":\"expired_key\""), "{text}");
    assert!(text.contains("\"param\":\"sk-...\""), "{text}");
    assert!(text.contains("\"code\":\"401\""), "{text}");
    assert!(
        text.contains("Authentication Error - Expired Key."),
        "{text}"
    );
    assert!(!reached.load(Ordering::Acquire));
}
