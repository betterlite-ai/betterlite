#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::read_to_string;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::handler::{AuthErrorSettings, LogSwitches};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use rstest::rstest;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use crate::routes;
use crate::routes::tests::state_for;
use crate::state::auth_errors::AuthFailureHook;

const ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const DENIED_IP: &str = "203.0.113.9";
const ALLOWED_IP: &str = "10.0.0.1";

fn config(extra: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n  allowed_ips: [10.0.0.1]\n  \
         use_x_forwarded_for: true\n{extra}"
    ))
    .unwrap()
}

enum Reply {
    Replace,
    Raise,
}

struct Hook {
    reply: Reply,
    // route, metadata and the original failure the callback was handed
    seen: Mutex<Vec<(String, Option<Json>, String)>>,
}

impl Hook {
    fn replying(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl AuthFailureHook for Hook {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        self.seen.lock().unwrap().push((
            call.route.to_owned(),
            call.request_data.get("metadata").cloned(),
            call.original.to_string(),
        ));
        match self.reply {
            Reply::Replace => Ok(Some(AuthFailure::Http {
                detail: "rejected by a callback".to_owned(),
                param: None,
                status_code: 429,
                invalid_virtual_key: false,
            })),
            Reply::Raise => Err(HookError::Raised),
        }
    }
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

async fn send(hook: Option<&Arc<Hook>>, key: &str) -> (StatusCode, String, bool) {
    send_with(hook, key, "", DENIED_IP).await
}

async fn send_with(
    hook: Option<&Arc<Hook>>,
    key: &str,
    extra: &str,
    forwarded_for: &str,
) -> (StatusCode, String, bool) {
    let state = state_for(&config(extra));
    if let Some(installed) = hook {
        let cloned = Arc::clone(installed);
        let stored: Arc<dyn AuthFailureHook> = cloned;
        assert!(
            state
                .auth_errors
                .hook
                .lock()
                .unwrap()
                .replace(stored)
                .is_none(),
            "a fresh slot takes the hook"
        );
    }
    let reached = Arc::new(AtomicBool::new(false));
    let application = routes::tests::router(
        state,
        Router::new().route(ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(Arc::clone(&reached)));
    let request = Request::builder()
        .method("POST")
        .uri(ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, "curl/8.5")
        .header("x-forwarded-for", forwarded_for)
        .body(Body::from(r#"{"model":"gpt-4o"}"#))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    (status, text, reached.load(Ordering::Acquire))
}

#[test]
fn stage_is_registered() {
    let switches = "  allow_requests_on_db_unavailable: true\nlitellm_settings:\n  \
                    log_auth_failure_key_identity: true\n  log_client_error_tracebacks: true\n";
    let slot = &state_for(&config(switches)).auth_errors;
    let expected = AuthErrorSettings {
        log: LogSwitches {
            client_error_tracebacks: true,
            key_identity: true,
        },
        allow_on_outage: true,
        use_x_forwarded_for: true,
    };
    assert_eq!(slot.settings, expected);
    assert!(slot.routes.is_some() && slot.redactor.is_some());
    assert!(slot.hook().is_none());
    let defaults = &state_for(&config("")).auth_errors.settings;
    assert_eq!(
        (defaults.log, defaults.allow_on_outage),
        (LogSwitches::default(), false)
    );
}

#[tokio::test]
async fn failure_stops_downstream() {
    let hook = Hook::replying(Reply::Replace);
    let (status, text, reached) = send(Some(&hook), MASTER_KEY).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!reached);
    let expected = r#"{"error":{"message":"rejected by a callback","type":"auth_error","param":"None","code":"429"}}"#;
    assert_eq!(text, expected);
    let seen = hook.seen.lock().unwrap();
    let Some((route, metadata, original)) = seen.first() else {
        panic!("the failure hook runs once");
    };
    assert_eq!((seen.len(), route.as_str()), (1, ROUTE));
    let client = BTreeMap::from([
        ("requester_ip_address", Json::Text(DENIED_IP.to_owned())),
        ("user_agent", Json::Text("curl/8.5".to_owned())),
    ]);
    let Some(Json::Object(stamped)) = metadata else {
        panic!("the hook sees the client context");
    };
    let ordered: BTreeMap<&str, Json> = stamped
        .iter()
        .map(|(name, value)| (name.as_str(), value.clone()))
        .collect();
    assert_eq!(ordered, client);
    assert!(original.contains("Access forbidden: IP address 203.0.113.9"));
}

#[tokio::test]
async fn outage_setting_never_lets_an_unmatched_key_through() {
    let hook = Hook::replying(Reply::Raise);
    let outage = "  allow_requests_on_db_unavailable: true\n";
    let (status, _, reached) = send_with(Some(&hook), "sk-wrong-key", outage, DENIED_IP).await;
    assert_eq!(
        (status, reached),
        (StatusCode::INTERNAL_SERVER_ERROR, false)
    );
    assert_eq!(hook.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn raising_hook_answers_500_without_the_key() {
    let hook = Hook::replying(Reply::Raise);
    let (status, text, reached) = send(Some(&hook), MASTER_KEY).await;
    assert_eq!(
        (status, text.as_str(), reached),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            false
        )
    );
}

#[tokio::test]
async fn without_a_hook_the_raised_failure_is_answered_and_logged() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let (status, text, reached) = send(None, MASTER_KEY).await;
    drop(guard);
    assert_eq!((status, reached), (StatusCode::FORBIDDEN, false));
    assert!(text.contains(r#""code":"403""#), "{text}");
    let output = read_to_string(log.path()).unwrap();
    let line = concat!(
        "ERROR LiteLLM Proxy: litellm.proxy.proxy_server.user_api_key_auth(): Exception occ",
        "ured - Access forbidden: IP address 203.0.113.9"
    );
    assert!(output.contains(line), "{output}");
    assert!(output.contains("requester_ip=\"203.0.113.9\""), "{output}");
    assert!(!output.contains(MASTER_KEY), "{output}");
}

// LiteLLM hands every builder exception to the failure hook, a missing credential included
#[rstest]
#[case::invalid_key("sk-wrong-key", "No connected db.")]
#[case::malformed_key("", "Malformed API Key passed in. Ensure Key has `Bearer ` prefix.")]
#[tokio::test]
async fn builder_failures_reach_the_hook_through_the_production_router(
    #[case] key: &str,
    #[case] original: &str,
) {
    let hook = Hook::replying(Reply::Replace);
    let (status, text, reached) = send_with(Some(&hook), key, "", ALLOWED_IP).await;
    assert!(!reached);
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        text,
        r#"{"error":{"message":"rejected by a callback","type":"auth_error","param":"None","code":"429"}}"#
    );
    let seen: Vec<String> = hook
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, failure)| failure.clone())
        .collect();
    assert_eq!(seen, vec![original.to_owned()]);
}

// AuthExceptionHandler reads the module attribute per failure, so a stored flag decides the next failure log
#[test]
fn db_override_log_auth_failure_key_identity() {
    let switches = "litellm_settings:\n  log_auth_failure_key_identity: true\n  \
                    log_client_error_tracebacks: true\n";
    let state = state_for(&config(switches));
    let slot = &state.auth_errors;
    assert_eq!(slot.current_settings(&state.shared), slot.settings);
    state
        .shared
        .config_sync
        .runtime_overrides
        .set("log_auth_failure_key_identity", JsonValue::Bool(false));
    let expected = AuthErrorSettings {
        log: LogSwitches {
            client_error_tracebacks: true,
            key_identity: false,
        },
        allow_on_outage: false,
        use_x_forwarded_for: true,
    };
    assert_eq!(slot.current_settings(&state.shared), expected);
}
