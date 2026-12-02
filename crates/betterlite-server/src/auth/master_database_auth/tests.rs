#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use betterlite_auth::master_database_auth::ports::MasterKeyCacheSink;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::key_user_writes::hash::hash_token;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::routes;
use crate::routes::tests::state_for;

const MASTER_KEY: &str = "secret-master-key";
const CHAT_ROUTE: &str = "/v1/chat/completions";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

// the master branch schedules its pre-overlay copy under hash_token(master_key); the sink records what it was given
#[derive(Default)]
struct ScheduledCache {
    hashes: Mutex<Vec<String>>,
}

impl ScheduledCache {
    fn hashes(&self) -> Vec<String> {
        self.hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl MasterKeyCacheSink for ScheduledCache {
    fn schedule(&self, hashed_token: String, _token: &UserAPIKeyAuth) {
        self.hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hashed_token);
    }
}

async fn subject_of(
    Extension(reached): Extension<Arc<AtomicBool>>,
    Extension(context): Extension<AuthContext>,
) -> String {
    reached.store(true, Ordering::Release);
    context.principal.subject
}

#[tokio::test]
async fn stage_registered_in_real_server() {
    let state = state_for(&config());
    let cache = Arc::new(ScheduledCache::default());
    *state
        .master_database_auth
        .cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::<ScheduledCache>::clone(&cache));
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = Request::builder()
        .method("GET")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&reached));
    let application = routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route(CHAT_ROUTE, get(subject_of)),
        Router::new(),
    );
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let subject = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    assert_eq!(subject, "master_key");
    assert!(reached.load(Ordering::Acquire));
    assert_eq!(cache.hashes(), vec![hash_token(MASTER_KEY)]);
}
