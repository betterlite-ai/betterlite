#![cfg(test)]

use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_core::routes::CallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{ANSWER, CLIENT_SIDE, JSON_TYPE, SSE_TYPE, USAGE_CHUNKS, ask, header, user_chat};
use crate::app::inference::response_cache::tests::memory_cache;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::cache_routes::live::LiveCache;
use crate::proxy_logging::deferred_stream::post_call_guardrails_active;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app};
use crate::state::ServerState;
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

const CACHED: &str = r#""cache_responses":true,"num_retries":0,"#;
const KEY: &str = "x-litellm-cache-key";
const SEARCH: &str = "litellm_settings:\n  callbacks: [websearch_interception]\n  websearch_interception_params:\n    enabled_providers: [openai]\n";

fn cache_on(state: &ServerState) {
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
}

#[derive(Default)]
struct Hooks {
    pre: AtomicUsize,
    successful_tools: Mutex<Vec<Json>>,
}

impl CallbackLogger for Hooks {
    fn callback_name(&self) -> &'static str {
        "hook_counter"
    }
}

#[async_trait]
impl DeploymentHook for Hooks {
    async fn pre_call_deployment_hook(
        &self,
        _request: &mut RequestMap,
        _call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        self.pre.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    async fn success_deployment_hook(
        &self,
        request_data: &RequestMap,
        _response: &Json,
        _call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        let tools = request_data.get("tools").unwrap();
        self.successful_tools.lock().unwrap().push(tools.clone());
        Ok(None)
    }
}

#[rstest]
#[case::ordinary(false)]
#[case::converted(true)]
#[tokio::test]
async fn websearch_rewrites_tools_before_both_cache_lookups(#[case] stream: bool) {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let settings = format!("{CLIENT_SIDE}{SEARCH}");
    let (app, state, _test) = hooked_app("openai/gpt-4o", upstream.address, &settings).await;
    cache_on(&state);
    state
        .sdk_callbacks
        .install(&state.config, &state.shared)
        .unwrap();
    let hooks = record_tools(&state);
    let tools = r#","tools":[{"type":"function","function":{"name":"litellm_web_search","description":"before-rewrite","parameters":{"type":"object"}}}]"#;
    let extra = format!(r#","stream":{stream}{tools}"#);
    let body = user_chat(&upstream.address.to_string(), CACHED, &extra);
    let first = ask(app.clone(), &body).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains("litellm_web_search"), "{}", sent.body);
    assert!(!sent.body.contains("before-rewrite"), "{}", sent.body);
    state.shared.cache_writes.wait_idle().await;
    let repeat = body.replace("before-rewrite", "different-description");
    let second = ask(app, &repeat).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert!(header(&second.headers, KEY).is_some());
    if stream {
        assert!(!sent.body.contains(r#""stream":true"#));
        assert!(
            header(&second.headers, "content-type")
                .unwrap()
                .starts_with("text/event-stream")
        );
        assert!(second.body.contains("data: [DONE]"), "{}", second.body);
    }
    assert_eq!(hooks.pre.load(Ordering::SeqCst), 2_usize);
    let wire: RequestMap = serde_json::from_str(&sent.body).unwrap();
    let recorded = hooks.successful_tools.lock().unwrap();
    assert_eq!(
        recorded.as_slice(),
        slice::from_ref(wire.get("tools").unwrap())
    );
}

#[rstest]
#[case::immediate_stream(
    false,
    r#","stream":true,"stream_options":{"include_usage":true}"#,
    SSE_TYPE,
    USAGE_CHUNKS
)]
#[case::deferred_stream(true, r#","stream":true"#, SSE_TYPE, USAGE_CHUNKS)]
#[case::full_reply(false, "", JSON_TYPE, ANSWER)]
#[tokio::test]
async fn a_user_router_replay_logs_one_free_hit(
    #[case] guarded: bool,
    #[case] extra: &str,
    #[case] content_type: (&str, &str),
    #[case] answer: &str,
) {
    let upstream = serve(reply("200 OK", &[content_type], answer), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o", upstream.address, CLIENT_SIDE).await;
    cache_on(&state);
    let body = user_chat(&upstream.address.to_string(), CACHED, extra);
    let first = ask(app.clone(), &body).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert!(header(&first.headers, KEY).is_none());
    upstream.finish().unwrap();
    state.shared.cache_writes.wait_idle().await;
    guard_post_call(&test.logging, guarded);
    assert_eq!(post_call_guardrails_active(&test.logging).await, guarded);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let second = ask(app, &body).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert!(header(&second.headers, KEY).is_some(), "{}", second.body);
    let cost = header(&second.headers, "x-litellm-response-cost").unwrap();
    assert_eq!(cost.parse::<Decimal>().unwrap(), Decimal::ZERO);
    assert!(!second.body.contains("_hidden_params"), "{}", second.body);
    drain_tasks(&state).await;
    let logged = seen.logged();
    let [hit] = logged.as_slice() else {
        panic!("expected one replay log, got {logged:?}");
    };
    assert_eq!(hit.cache_hit, Some(true));
    assert_eq!(hit.response_cost, Decimal::ZERO);
}

fn record_tools(state: &ServerState) -> Arc<Hooks> {
    let hooks = Arc::new(Hooks::default());
    let counter = SdkCallbackEntry {
        name: hooks.callback_name().to_owned(),
        deployment: Some(Arc::<Hooks>::clone(&hooks)),
        agentic: None,
        pre_request: None,
        search: None,
    };
    state
        .sdk_callbacks
        .replace(hooks.callback_name(), Some(counter))
        .unwrap();
    hooks
}
