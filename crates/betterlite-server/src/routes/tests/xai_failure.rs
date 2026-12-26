#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::routes::CallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::management_effects::wrapper::default_management_auth;
use crate::routes::chat::call_hooks::{Hooked, RouteHooks};
use crate::state::ServerState;

// the body the rejecting xAI upstream answers, which _complete_xai posts as str(e)
pub(crate) const REJECTION: &str =
    r#"{"error":{"message":"grok refused the call","type":"invalid_request_error"}}"#;

// one xAI deployment named g behind the given base, with a key so no OAuth login runs
pub(crate) fn xai_config(api_base: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: xai/grok-4\n      api_base: {api_base}\n      api_key: xai-key\n"
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap()
}

pub(crate) fn rejecting() -> Serving {
    let headers = [("content-type", "application/json")];
    serve(
        reply("400 Bad Request", &headers, REJECTION),
        Duration::ZERO,
    )
    .unwrap()
}

// the pre-call step's state, shared the way the route holds it after RouteHooks::attach
pub(crate) fn step_state() -> Arc<Mutex<LoggingState>> {
    Arc::new(Mutex::new(logging_state()))
}

// the step's hooks and data for one route call over the given state, as RouteHooks::attach builds them
pub(crate) fn hooked(
    server: &ServerState,
    call_type: CallType,
    logging: &Arc<Mutex<LoggingState>>,
) -> Hooked {
    let hooks = RouteHooks {
        logging: Arc::clone(&server.shared.proxy_logging),
        key: default_management_auth(None).unwrap(),
        call_type,
        tasks: TaskTracker::new(),
        request_headers: BTreeMap::new(),
    };
    Hooked {
        hooks,
        data: JsonMap::new(),
        logging: Arc::clone(logging),
        answered_at: Utc::now().fixed_offset(),
    }
}

// _complete_xai's post_call landed on the step's state: its call id kept, the error text, the input and the post event
pub(crate) fn assert_posted(logging: &Mutex<LoggingState>) {
    let posted = logging.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(posted.litellm_call_id, CALL_ID);
    let details = &posted.model_call_details;
    assert_eq!(
        details.get("original_response"),
        Some(&Json::Text(REJECTION.to_owned()))
    );
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text("post_api_call".to_owned()))
    );
    assert!(
        matches!(details.get("input"), Some(Json::List(messages)) if !messages.is_empty()),
        "{details:?}"
    );
}
