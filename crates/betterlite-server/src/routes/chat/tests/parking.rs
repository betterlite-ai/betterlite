use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};

use super::call_hooks::{ASKED_STREAM, STREAM};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::deferred_stream::tests::support::{
    DataWriter, FakeBases, Hooked, Listed, WRITTEN, hook_execution, installed_parts, lock,
};
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};
use crate::state::ServerState;

const GUARD: &str = "chatParkingGuard";

// A booted chat route whose ProxyLogging lists one post-call guardrail, with a recording success logger
struct Parked {
    app: Router,
    state: Arc<ServerState>,
    hooked: Arc<Hooked>,
    seen: Arc<SeenSuccesses>,
    upstream: Serving,
    // the proxy logging the app serves with, kept alive for the request
    _test: TestProxyLogging,
}

fn post_call() -> Option<LitellmParamsMode> {
    Some(LitellmParamsMode::One("post_call".to_owned()))
}

async fn parked(
    event_hook: Option<LitellmParamsMode>,
    writer: bool,
    answer: Result<Option<JsonValue>, ProxyHookError>,
) -> Parked {
    let streamed = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(streamed, Duration::ZERO).unwrap();
    let (app, state, test) = Box::pin(hooked_app("openai/gpt-4o-mini", upstream.address, "")).await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let bases = FakeBases(BTreeMap::from([(GUARD, event_hook)]));
    install_stream_parts(&test.logging, installed_parts(&hook_execution(bases))).unwrap();
    let hooked = Arc::new(Hooked::named(GUARD, answer));
    let listed: Arc<dyn ProxyCallback> = Arc::<Hooked>::clone(&hooked);
    add_guardrail_callbacks(&test.logging, Arc::new(Listed(vec![listed])));
    if writer {
        let iterator: Arc<dyn ProxyCallback> = Arc::new(DataWriter);
        test.logging
            .callbacks
            .write()
            .unwrap()
            .push(CallbackEntry::Built(iterator));
    }
    Parked {
        app,
        state,
        hooked,
        seen,
        upstream,
        _test: test,
    }
}

// streams the chat request through the route and waits for the logs it scheduled
async fn streamed(parked: Parked) -> (Arc<Hooked>, Arc<SeenSuccesses>) {
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = Box::pin(exchanged(parked.app, request, parked.upstream)).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    drain_tasks(&parked.state).await;
    (parked.hooked, parked.seen)
}

#[tokio::test]
async fn chat_parking_blocked_stream_logs_once_after_the_hook_ran_on_the_assembled_response() {
    let blocked = ProxyHookError::Http {
        status: 400,
        detail: "the guardrail blocked the stream".to_owned(),
    };
    let (hooked, seen) = streamed(parked(post_call(), false, Err(blocked)).await).await;
    let hooks = lock(&hooked.seen).clone();
    assert_eq!(hooks.len(), 1);
    let (_data, response) = &hooks[0];
    assert_eq!(
        response.get("object"),
        Some(&JsonValue::String("chat.completion".to_owned()))
    );
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
}

#[tokio::test]
async fn chat_parking_hook_reads_the_streams_request_data_writes() {
    let (hooked, seen) = streamed(parked(post_call(), true, Ok(None)).await).await;
    let hooks = lock(&hooked.seen).clone();
    assert_eq!(hooks.len(), 1);
    let (data, _response) = &hooks[0];
    assert_eq!(data.get(WRITTEN), Some(&JsonValue::Bool(true)));
    assert_eq!(seen.logged().len(), 1);
}

#[tokio::test]
async fn chat_parking_without_an_event_hook_logs_once_and_never_runs_the_hook() {
    let (hooked, seen) = streamed(parked(None, false, Ok(None)).await).await;
    assert_eq!(hooked.calls(), 0);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
}
