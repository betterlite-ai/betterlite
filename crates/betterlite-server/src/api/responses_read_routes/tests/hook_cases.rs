use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::harness::{
    Answer, FakeProcessor, FakeReply, MODEL_BODY, MemoryCache, managed_response_id, master_config,
    memory_store, no_cache_store, provider_request, read_state, record_for, router_for, send,
};
use crate::api::responses_read_routes::processor::ResponsesProcessor;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::chat::call_hooks::tests::{drain_tasks, json};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const HOOKED_GET: &str = r#"{"id":"resp_hooked","model":"gpt-4o-mini","object":"response","created_at":1,"status":"completed","output":[]}"#;

// the read routes over a fake provider, with a recording ProxyLogging in place of the server's hook steps
struct Rig {
    server: Arc<ServerState>,
    router: Router,
    test: TestProxyLogging,
    fake: Arc<FakeProcessor>,
}

fn rig(reply: FakeReply, polling: Arc<dyn PollingRouteStore>) -> Rig {
    let server = state_for(&master_config());
    let fake = FakeProcessor::new(reply);
    let processor: Arc<dyn ResponsesProcessor> = Arc::<FakeProcessor>::clone(&fake);
    let (mut state, _recorder) = read_state(&server, ModelDefaults::default(), processor, polling);
    let test = proxy_logging().unwrap();
    state.hooks = Arc::new(HandlerHooks {
        logging: Arc::clone(&test.logging),
        tasks: server.shared.http.tracker.clone(),
    });
    Rig {
        router: router_for(state),
        server,
        test,
        fake,
    }
}

async fn read(rig: &Rig, method: Method, path: &str) -> Answer {
    let request = provider_request(method, path, MODEL_BODY, &master_caller(), "read-call");
    send(&rig.router, request).await
}

fn refusal() -> ProxyHookError {
    ProxyHookError::Http {
        status: 403,
        detail: String::from("the read hook refused"),
    }
}

#[tokio::test]
async fn read_hooks_get_answers_the_hooked_body_with_the_route_encryption() {
    let rig = rig(FakeReply::Get, no_cache_store());
    rig.test
        .hooks
        .set_success(Ok(serde_json::from_str(HOOKED_GET).unwrap()));
    let header = (String::from("x-read-hook"), String::from("set"));
    rig.test.hooks.set_headers(BTreeMap::from([header]));
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let answer = read(&rig, Method::GET, &format!("/v1/responses/{managed}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("x-read-hook").as_deref(), Some("set"));
    let returned = answer.json()["id"].as_str().unwrap().to_owned();
    // the hook's id went out encrypted, so the route encrypted the hooked body and not the provider's
    assert_ne!(returned, "resp_hooked");
    let mut decision = IndexMap::from([(String::from("response_id"), Json::Text(returned))]);
    let principal = master_caller().principal;
    let policy = &ResponsesReadState::from_server(&rig.server).policy;
    policy
        .authorize(ResponsesCall::Get, &mut decision, &principal)
        .unwrap();
    assert_eq!(
        decision["response_id"],
        Json::Text(String::from("resp_hooked"))
    );
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Unlisted("aget_responses")]);
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
    let statuses = rig.test.statuses.statuses();
    assert_eq!(
        statuses,
        [(String::from("read-call"), RequestStatus::Success)]
    );
}

#[rstest]
#[case::delete(FakeReply::Delete, Method::DELETE, "", "adelete_responses")]
#[case::cancel(FakeReply::Cancel, Method::POST, "/cancel", "acancel_responses")]
#[tokio::test]
async fn read_hooks_mutations_run_the_during_hook_with_their_route_type(
    #[case] reply: FakeReply,
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] route_type: &'static str,
) {
    let rig = rig(reply, no_cache_store());
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let answer = read(&rig, method, &format!("/v1/responses/{managed}{suffix}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    let calls = rig.test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Unlisted(route_type)]);
    assert_eq!(calls.successes, 1);
}

#[tokio::test]
async fn read_hooks_input_items_run_the_during_hook_as_alist_input_items() {
    let rig = rig(FakeReply::Items, no_cache_store());
    let path = "/v1/responses/resp_items/input_items";
    let answer = read(&rig, Method::GET, path).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["object"], "list");
    let calls = rig.test.hooks.calls();
    assert_eq!(
        calls.during,
        [HookCallType::Known(CallType::AlistInputItems)]
    );
    assert_eq!(calls.successes, 1);
}

#[tokio::test]
async fn read_hooks_input_items_during_failure_answers_its_error() {
    let rig = rig(FakeReply::Items, no_cache_store());
    rig.test.hooks.set_during(Err(refusal()));
    let answer = read(&rig, Method::GET, "/v1/responses/resp_items/input_items").await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let body = answer.json().to_string();
    assert!(body.contains("the read hook refused"), "{body}");
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    assert_eq!((calls.successes, calls.headers), (0, 0));
    assert!(rig.test.statuses.statuses().is_empty());
}

#[rstest]
#[case::guarded_hook_ok(true, false, StatusCode::OK, 1)]
#[case::guarded_hook_raises(true, true, StatusCode::FORBIDDEN, 0)]
#[case::unguarded_hook_raises(false, true, StatusCode::FORBIDDEN, 1)]
#[tokio::test]
async fn read_hooks_success_log_waits_for_the_post_call_hook_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] raises: bool,
    #[case] status: StatusCode,
    #[case] logged: usize,
) {
    let rig = rig(FakeReply::Get, no_cache_store());
    guard_post_call(&rig.server.shared.proxy_logging, guarded);
    let entry = json!([{"guardrail_name": "post-call-guard", "guardrail_status": "success"}]);
    let scripted = ScriptedHooks {
        inner: Arc::clone(&rig.test.hooks),
        during_delay: Duration::ZERO,
        guardrail_entry: Some(entry),
    };
    install_hooks_service(&rig.test.logging, Arc::new(scripted));
    if raises {
        rig.test.hooks.set_success(Err(refusal()));
    }
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&rig.server, &seen);
    let managed = managed_response_id(&rig.server, &master_caller().principal, "resp_ok");
    let answer = read(&rig, Method::GET, &format!("/v1/responses/{managed}")).await;
    assert_eq!(answer.status, status);
    drain_tasks(&rig.server).await;
    let entries = seen.logged();
    assert_eq!(entries.len(), logged);
    if guarded && !raises {
        // the payload was built after the hook wrote its entry, so the log came after the hook
        assert_eq!(entries[0].guardrails, [String::from("post-call-guard")]);
        assert_eq!(entries[0].call_id, "read-call");
    }
}

#[tokio::test]
async fn read_hooks_polling_id_runs_no_hook() {
    let cache = Arc::new(MemoryCache::default());
    let polling_id = "litellm_poll_hooks";
    cache.seed(polling_id, &record_for(polling_id, "in_progress"));
    let rig = rig(FakeReply::Get, memory_store(cache));
    let answer = read(&rig, Method::GET, &format!("/v1/responses/{polling_id}")).await;
    assert_eq!(answer.status, StatusCode::OK);
    drain_tasks(&rig.server).await;
    let calls = rig.test.hooks.calls();
    assert!(calls.during.is_empty());
    assert_eq!((calls.successes, calls.headers, calls.failures), (0, 0, 0));
    assert!(rig.test.statuses.statuses().is_empty());
    assert!(rig.fake.calls().is_empty());
}
