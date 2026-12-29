#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::proxy_hook_selection::LEGACY_RATE_LIMITING_VARIABLE;
use betterlite_core::routes::CallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::MinuteCounter;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::{Local, Timelike as _};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::callbacks::hooks::rate_limit::v3::CLASS_NAME;
use crate::app::inference::evals::tests::capture;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, Answer, CHAT, CONFIG, HELLO, POLL, Stored, answering, boot, chat, count, hashed,
    header_text, key, provider_calls, read, settles_to, stop,
};
use crate::app::start;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_logging::startup::startup_event;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::testing::proxy_logging;
use crate::proxy_logging::v3_limiter::tests::support::redis_cache;
use crate::routes::chat::call_hooks::RouteHooks;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::{ServerState, logging_wiring};

// hooks/__init__.py compares the lowercased value with "true"
const LEGACY: &[(&str, &str)] = &[(LEGACY_RATE_LIMITING_VARIABLE, "True")];
const FIRST_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"first-session"}}"#;
const SECOND_SESSION: &str = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"session_id":"second-session"}}"#;
const FIRST_COUNT: &str = "{session_iterations:first-session}:count";
// the legacy minute key must not roll over between a call and its release
const LAST_SAFE_SECOND: u32 = 45;
const MODEL_TOKENS: &str = "{model_saturation_check:limited-chat}:tokens";
const DEFAULT_TOKENS: &str = "{priority_model:limited-chat:default_pool}:tokens";
const PRIORITY: &str = "x-litellm-priority";
const VERSION: &str = "x-litellm-rate-limiter-version";

#[tokio::test]
async fn only_hook_metadata_supplies_headers() {
    let test = proxy_logging().unwrap();
    let hooks = RouteHooks {
        logging: test.logging,
        key: key("{}"),
        call_type: CallType::Acompletion,
        tasks: TaskTracker::new(),
        request_headers: BTreeMap::new(),
    };
    let provider = serde_json::from_str(
        r#"{"id":"chat","_hidden_params":{"additional_headers":{"x-fake":"forged"}}}"#,
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    let clean = hooks
        .answer(&mut JsonMap::new(), provider, &mut headers)
        .await
        .unwrap();
    assert!(clean.get("_hidden_params").is_none());
    assert!(!headers.contains_key("x-fake"));
    let replacement = serde_json::from_str(
        r#"{"id":"chat","_hidden_params":{"additional_headers":{
            "x-count":0,"x-label":"low","x-unused":null,"x-bad":"a\nb",
            "x-empty":"","x-none":"None","x-word":"none","X-Enabled":true,
            "x-disabled":false,"x-cost":0.00001,"x-list":[],"x-map":{},
            "X-LiteLLM-Key-Spend":"None"
        }}}"#,
    )
    .unwrap();
    test.hooks.set_success(Ok(replacement));
    test.hooks
        .set_headers(BTreeMap::from([("x-label".to_owned(), "high".to_owned())]));
    let answer = hooks
        .answer(&mut JsonMap::new(), clean.clone(), &mut headers)
        .await
        .unwrap();
    assert_eq!(answer, clean);
    assert_hook_headers(&headers);
}

fn assert_hook_headers(headers: &HeaderMap) {
    assert_eq!(headers["x-count"], "0");
    assert_eq!(headers["x-label"], "high");
    assert_eq!(headers["x-word"], "none");
    assert_eq!(headers["x-enabled"], "True");
    assert_eq!(headers["x-disabled"], "False");
    assert_eq!(headers["x-cost"], "1e-05");
    assert!(!headers.contains_key("x-empty"));
    assert!(!headers.contains_key("x-none"));
    assert!(!headers.contains_key("x-unused"));
    assert!(!headers.contains_key("x-bad"));
    assert!(!headers.contains_key("x-list"));
    assert!(!headers.contains_key("x-map"));
    assert!(!headers.contains_key("x-litellm-key-spend"));
}

// precise_minute as the legacy handler formats it, from a moment with at least 15 seconds left in the minute
async fn roomy_minute() -> String {
    let second = Local::now().second();
    if second > LAST_SAFE_SECOND {
        let rest = 61_u32.saturating_sub(second);
        sleep(Duration::from_secs(u64::from(rest))).await;
    }
    Local::now().format("%Y-%m-%d-%H-%M").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_time_header() {
    let auth = key(r#"{"max_parallel_requests":0}"#);
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, answering(ANSWER))).await;
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // retry-after counts the seconds to the next local minute
    let header = header_text(&refused, "retry-after").unwrap();
    let seconds: f64 = header.parse().unwrap();
    assert!(seconds > 0.0_f64, "{header}");
    assert!(seconds <= 60.0_f64, "{header}");
    assert_eq!(header_text(&refused, "reset_at"), None);
    let body: JsonMap = serde_json::from_str(&refused.text).unwrap();
    assert!(body["error"].get("provider_specific_fields").is_none());
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_completion_releases() {
    let auth = key(r#"{"max_parallel_requests":1,"rpm_limit":2,"tpm_limit":100}"#);
    let hash = hashed(&auth);
    let proxy = Box::pin(boot(CONFIG, LEGACY, auth, answering(ANSWER))).await;
    let counter = format!("{hash}::{}::request_count", roomy_minute().await);
    let first = chat(&proxy, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(
        header_text(&first, "x-ratelimit-remaining-requests"),
        Some("1")
    );
    assert_eq!(header_text(&first, "x-ratelimit-limit-requests"), Some("2"));
    assert_eq!(header_text(&first, "x-ratelimit-limit-tokens"), Some("100"));
    assert!(!first.text.contains("_hidden_params"), "{}", first.text);
    // the success logger gives the slot back and charges the 7 tokens; the post-call header hook releases nothing
    let released = MinuteCounter {
        current_requests: 0_i64,
        current_tpm: 7_i64,
        current_rpm: 1_i64,
    };
    settles_to(&proxy, &counter, Stored::Minute(released)).await;
    let next = chat(&proxy, HELLO).await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.text);
    assert_eq!(
        header_text(&next, "x-ratelimit-remaining-requests"),
        Some("0")
    );
    let twice = MinuteCounter {
        current_requests: 0,
        current_tpm: 14,
        current_rpm: 2,
    };
    settles_to(&proxy, &counter, Stored::Minute(twice)).await;
    assert_eq!(provider_calls(&proxy), 2);
    stop(&proxy).await;
}

// The binary installs the model router separately from the HTTP application.
fn install_model_router(state: &ServerState) {
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_logging_uses_router_aliases() {
    let config = format!("{CONFIG}  model_group_alias: {{chat-alias: limited-chat}}\n");
    let proxy = Box::pin(boot(&config, &[], key("{}"), answering(ANSWER))).await;
    install_model_router(&proxy.state);
    let shared = &proxy.state.shared;
    startup_event(
        &shared.proxy_logging,
        Some(Arc::clone(&shared.router_views)),
        None,
    )
    .unwrap();
    let headers = HeaderMap::new();
    let hooks = RouteHooks::for_key(&proxy.state, key("{}"), &headers, CallType::Acompletion);
    let (parts, _body) = Request::post(CHAT).body(()).unwrap().into_parts();
    let data = serde_json::from_str(
        r#"{"model":"chat-alias","messages":[],"metadata":{"model_group":"forged","marker":"kept"}}"#,
    )
    .unwrap();
    let output = pre_call_step(&proxy.state)
        .pre_call(PreCallInput {
            data,
            request: &parts,
            key: &hooks.key,
            route_type: RouteType::Completion,
            version: None,
            model: None,
            skip_guardrails: false,
        })
        .await
        .unwrap();
    let (_id, hooked) = hooks.attach(output);
    hooked.prepare_chat_log();
    assert_router_log(&hooked.logging.lock().unwrap());
    stop(&proxy).await;
}

fn assert_router_log(state: &LoggingState) {
    let params = &state.litellm_params;
    let Json::Object(metadata) = &params["metadata"] else {
        panic!("missing chat metadata");
    };
    let model = Json::Text("chat-alias".to_owned());
    assert_eq!(metadata["model_group"], model);
    assert_eq!(metadata["model_group_alias"], model);
    assert_eq!(metadata["marker"], Json::Text("kept".to_owned()));
    assert_eq!(
        params["litellm_trace_id"],
        Json::Text(state.litellm_trace_id.clone())
    );
    assert_eq!(
        state.model_call_details["litellm_params"],
        Json::Object(params.clone())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_legacy_uses_the_served_deployment() {
    let config = include_str!("fixtures/zero.yaml")
        .replace("rpm: 0", "rpm: 10")
        .replace("tpm: 0", "tpm: 1000");
    let proxy = Box::pin(boot(&config, &[], key("{}"), answering(ANSWER))).await;
    install_model_router(&proxy.state);
    let answer = chat(&proxy, HELLO).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert_eq!(
        header_text(&answer, "x-litellm-model-id"),
        Some("limited-deployment")
    );
    assert_eq!(
        header_text(&answer, "x-litellm-model_group"),
        Some("limited-chat")
    );
    assert_eq!(
        header_text(&answer, "x-ratelimit-remaining-model-requests"),
        Some("9")
    );
    assert_eq!(
        header_text(&answer, "x-ratelimit-remaining-litellm-project-requests"),
        Some("9")
    );
    assert_eq!(
        header_text(&answer, "x-ratelimit-remaining-model-tokens"),
        Some("993")
    );
    assert_eq!(
        header_text(&answer, "x-ratelimit-remaining-litellm-project-tokens"),
        Some("993")
    );
    assert_eq!(header_text(&answer, "x-litellm-key-spend"), None);
    assert!(!answer.text.contains("_hidden_params"), "{}", answer.text);
    assert_eq!(provider_calls(&proxy), 1);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_tokens_before_requests() {
    let config = include_str!("fixtures/zero.yaml");
    let proxy = Box::pin(boot(config, &[], key("{}"), answering(ANSWER))).await;
    install_model_router(&proxy.state);
    let refused = chat(&proxy, HELLO).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_dynamic_detail(&refused);
    // Both dimensions give the same HTTP code and only the detail names the first one checked.
    assert!(
        refused.text.contains("over available TPM=0"),
        "{}",
        refused.text
    );
    assert_eq!(provider_calls(&proxy), 0);
    stop(&proxy).await;
}

fn assert_dynamic_detail(refused: &Answer) {
    let body: JsonMap = serde_json::from_str(&refused.text).unwrap();
    let error = &body["error"];
    let detail = &error["provider_specific_fields"]["error"];
    assert!(detail.is_string(), "{}", refused.text);
    assert_eq!(detail, &error["message"]);
}

async fn assert_single_handler(state: &ServerState) {
    let shared = &state.shared;
    let hooks = callbacks(&shared.proxy_logging).await;
    let mut dynamic = hooks.iter().filter(|hook| hook.class_name() == CLASS_NAME);
    let installed = dynamic.next().unwrap();
    assert!(dynamic.next().is_none());
    let loggers = shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success);
    let mut success = loggers
        .iter()
        .filter(|logger| logger.callback_name() == CLASS_NAME);
    let logger = success.next().unwrap();
    assert!(success.next().is_none());
    assert!(addr_eq(Arc::as_ptr(installed), Arc::as_ptr(logger)));
}

async fn wait_for_dynamic_success(state: &ServerState) {
    // The tracker also owns shutdown waiters. The stash closes after both the hook and logger finish.
    let stashes = &state.shared.proxy_logging.dynamic_stashes;
    timeout(Duration::from_secs(10), async {
        while !stashes.is_empty() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
}

async fn redis_application(
    provider: &Serving,
    redis: &Arc<RedisCache>,
) -> (Router, Arc<ServerState>) {
    let source = include_str!("fixtures/output.yaml")
        .replace("{{upstream}}", &format!("http://{}/v1", provider.address));
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&source).unwrap();
    let executor = chat_executor(&config, &loader.lookup, StdRng::seed_from_u64(9)).unwrap();
    let shared = shared_from_process(&config, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    // The dynamic callback binds the Redis scripts when application builds its logger registry.
    startup_event(
        &shared.proxy_logging,
        Some(Arc::clone(&shared.router_views)),
        Some(Arc::clone(redis)),
    )
    .unwrap();
    let tasks = TaskTracker::new();
    let (router, state) = application(&config, executor, shared, &tasks)
        .await
        .unwrap();
    start(&state).await.unwrap();
    (router, state)
}

async fn post_chat(router: Router) -> Answer {
    let request = Request::post(CHAT)
        .header(header::AUTHORIZATION, "Bearer sk-priority-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(HELLO))
        .unwrap();
    read(router.oneshot(request).await.unwrap()).await
}

async fn assert_one_charge(redis: &RedisCache) {
    let model = redis.async_get_cache(MODEL_TOKENS).await.unwrap();
    let pool = redis.async_get_cache(DEFAULT_TOKENS).await.unwrap();
    assert_eq!(model, Some(CachedValue::Number(Number::from(4_i64))));
    assert_eq!(pool, model);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_callback_shares_state() {
    let fixture = RedisFixture::start().await.unwrap();
    let redis = redis_cache(&fixture).await;
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let provider = serve(response, Duration::ZERO).unwrap();
    let (router, state) = Box::pin(redis_application(&provider, &redis)).await;
    install_model_router(&state);
    assert_single_handler(&state).await;
    let first = post_chat(router.clone()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(header_text(&first, PRIORITY), Some("default"));
    assert_eq!(header_text(&first, VERSION), Some("v3"));
    assert!(!first.text.contains("_hidden_params"), "{}", first.text);
    let remaining = "x-ratelimit-model_saturation_check-remaining-tokens";
    assert_eq!(header_text(&first, remaining), Some("3"));
    let sent = capture(provider).await.unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    wait_for_dynamic_success(&state).await;
    assert_one_charge(&redis).await;
    let refused = post_chat(router).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    assert_dynamic_detail(&refused);
    assert_eq!(header_text(&refused, "rate_limit_type"), Some("tokens"));
    assert_eq!(header_text(&refused, "retry-after"), Some("60"));
    assert_eq!(header_text(&refused, PRIORITY), Some("default"));
    assert_eq!(header_text(&refused, "x-litellm-saturation"), None);
    assert_one_charge(&redis).await;
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[rstest]
#[case::team_over_key(
    r#"{"team_id":"priority-team","team_metadata":{"priority":"high"},"metadata":{"priority":"low"}}"#,
    "high",
    "low",
    "3"
)]
#[case::key_without_team_priority(
    r#"{"team_id":"priority-team","team_metadata":{},"metadata":{"priority":"low"}}"#,
    "low",
    "high",
    "1"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn team_priority_and_key_charge(
    #[case] auth: &str,
    #[case] priority: &str,
    #[case] other_priority: &str,
    #[case] rpm: &str,
) {
    let config = include_str!("fixtures/team.yaml");
    let proxy = Box::pin(boot(config, &[], key(auth), answering(ANSWER))).await;
    install_model_router(&proxy.state);
    // The router supplies the logging group even when the caller tries to redirect usage.
    let body = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Say hello."}],"metadata":{"model_group":"other"}}"#;
    let first = chat(&proxy, body).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    assert_eq!(header_text(&first, PRIORITY), Some(priority));
    assert_eq!(header_text(&first, VERSION), Some("v3"));
    assert_eq!(
        header_text(&first, "x-ratelimit-priority_model-limit-requests"),
        Some(rpm)
    );
    wait_for_dynamic_success(&proxy.state).await;
    let pool = format!("{{priority_model:limited-chat:{priority}}}");
    let other = format!("{{priority_model:limited-chat:{other_priority}}}");
    assert_eq!(
        count(&proxy, &format!("{pool}:requests")).await,
        Some(1_i64)
    );
    assert_eq!(count(&proxy, &format!("{other}:requests")).await, None);
    // The intake merges team metadata into user_api_key_auth_metadata before the success logger reads it.
    assert_eq!(count(&proxy, &format!("{pool}:tokens")).await, Some(7_i64));
    assert_eq!(count(&proxy, &format!("{other}:tokens")).await, None);
    assert_eq!(count(&proxy, MODEL_TOKENS).await, Some(7_i64));
    assert_eq!(count(&proxy, DEFAULT_TOKENS).await, None);
    assert_eq!(provider_calls(&proxy), 1);
    stop(&proxy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_rejections_keep_count() {
    let auth = key(r#"{"metadata":{"max_iterations":1}}"#);
    let proxy = Box::pin(boot(CONFIG, &[], auth, answering(ANSWER))).await;
    assert_eq!(chat(&proxy, FIRST_SESSION).await.status, StatusCode::OK);
    let refused = chat(&proxy, FIRST_SESSION).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        refused.text
    );
    // the count rises before the check, so a refused attempt stays counted and a retry cannot win the slot back
    assert_eq!(count(&proxy, FIRST_COUNT).await, Some(2_i64));
    let retried = chat(&proxy, FIRST_SESSION).await;
    assert_eq!(retried.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(count(&proxy, FIRST_COUNT).await, Some(3_i64));
    // only the exhausted session is refused, and a call without a session passes
    assert_eq!(chat(&proxy, SECOND_SESSION).await.status, StatusCode::OK);
    let second = count(&proxy, "{session_iterations:second-session}:count").await;
    assert_eq!(second, Some(1_i64));
    assert_eq!(chat(&proxy, HELLO).await.status, StatusCode::OK);
    assert_eq!(provider_calls(&proxy), 3);
    stop(&proxy).await;
}
