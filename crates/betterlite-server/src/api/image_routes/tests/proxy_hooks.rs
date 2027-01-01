mod cancellation;

use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::{Serving, serve};

use super::*;
use crate::app::inference::handler_hooks::tests::{SlowLogger, WritingHooks};
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::failure_hook::ports::RequestStatus;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::{
    Exchanged, drain_tasks, exchanged, hooked_app, posted,
};
use scopeguard::guard;

const GENERATION: &str = r#"{"model":"routed","prompt":"a cat"}"#;
const HOOKED: &str = r#"{"created":2,"data":[{"url":"https://hooked.example/cat.png"}]}"#;
const NO_RETRIES: &str = "router_settings:\n  num_retries: 0\n";

// the booted gateway over one dall-e-2 deployment, with the router the startup installs
async fn gateway(
    status: &str,
    body: &str,
) -> (Router, Arc<ServerState>, TestProxyLogging, Serving) {
    let upstream = serve(
        http_reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, state, test) = hooked_app("openai/dall-e-2", upstream.address, NO_RETRIES).await;
    assert!(install_router(&state, false));
    (app, state, test, upstream)
}

fn edit_posted() -> Request<Body> {
    let (content_type, body) = multipart(&[
        ("model", None, "routed"),
        ("prompt", None, "a hat"),
        ("image", Some("cat.png"), "abc"),
    ]);
    Request::post("/v1/images/edits")
        .header("content-type", content_type)
        .header("x-litellm-call-id", "client-call")
        .body(Body::from(body))
        .unwrap()
}

fn successes(test: &TestProxyLogging) -> usize {
    let statuses = test.statuses.statuses();
    statuses
        .iter()
        .filter(|(id, status)| id == "client-call" && *status == RequestStatus::Success)
        .count()
}

fn refusal() -> ProxyHookError {
    ProxyHookError::Http {
        status: 403,
        detail: String::from("the hook refused"),
    }
}

fn assert_refused(exchange: &Exchanged) {
    assert_eq!(exchange.status.as_u16(), 403, "{}", exchange.body);
    assert!(
        exchange.body.contains("the hook refused"),
        "{}",
        exchange.body
    );
}

#[tokio::test]
async fn proxy_hooks_generation_answers_the_hooked_body_and_header() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks
        .set_success(Ok(serde_json::from_str(HOOKED).unwrap()));
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-hook"),
        String::from("set"),
    )]));
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["data"][0]["url"], "https://hooked.example/cat.png");
    assert_eq!(
        header_of(&exchange.headers, "x-image-hook").as_deref(),
        Some("set")
    );
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.successes, calls.headers, calls.failures), (1, 1, 0));
    // image generation never calls during_call_hook
    assert!(calls.during.is_empty());
    assert_eq!(successes(&test), 1);
}

#[tokio::test]
async fn proxy_hooks_generation_post_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_success(Err(refusal()));
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_refused(&exchange);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.headers), (1, 0));
    assert_eq!(test.hooks.handed_failures()[0].error, refusal());
}

#[tokio::test]
async fn proxy_hooks_generation_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("429 Too Many Requests", PROVIDER_LIMIT).await;
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 429, "{}", exchange.body);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.successes), (1, 0));
    assert_eq!(successes(&test), 0);
}

#[tokio::test]
async fn proxy_hooks_edit_runs_the_during_call_hook_as_aimage_edit() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-hook"),
        String::from("edit"),
    )]));
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    assert_eq!(
        header_of(&exchange.headers, "x-image-hook").as_deref(),
        Some("edit")
    );
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Known(CallType::AimageEdit)]);
    assert_eq!((calls.successes, calls.failures), (1, 0));
    assert_eq!(successes(&test), 1);
}

#[rstest]
#[case::accepted(false, 200)]
#[case::refused(true, 403)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_hooks_edit_answers_while_the_served_edits_logger_is_stalled(
    #[case] refuses: bool,
    #[case] status: u16,
) {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    let slow = Arc::new(SlowLogger::default());
    record_successes(&state, &slow);
    if refuses {
        test.hooks.set_during(Err(refusal()));
    }
    let writing = WritingHooks {
        inner: Arc::clone(&test.hooks),
        wait_for_log: Some(Arc::clone(&slow.entered)),
        metadata: serde_json::from_str(r#"{"applied_guardrails":["image-guard"]}"#).unwrap(),
    };
    install_hooks_service(&test.logging, Arc::new(writing));
    let release = guard(&slow.release, Notify::notify_one);
    let request = exchanged(app, edit_posted(), upstream);
    let exchange = timeout(Duration::from_secs(5), request).await.unwrap();
    assert_eq!(exchange.status.as_u16(), status, "{}", exchange.body);
    assert!(!exchange.sent.is_empty());
    assert!(slow.seen.logged().is_empty());
    drop(release);
    drain_tasks(&state).await;
    let logged = slow.seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "client-call");
    let body = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(body["data"][0]["b64_json"], "YQ==");
    let calls = test.hooks.calls();
    if refuses {
        assert_refused(&exchange);
        assert_eq!((calls.failures, calls.successes), (1, 0));
        assert_eq!(successes(&test), 0);
    } else {
        assert_eq!((calls.failures, calls.successes), (0, 1));
        assert!(header_of(&exchange.headers, "x-hooked-model-id").is_some());
    }
}

#[tokio::test]
async fn proxy_hooks_edit_post_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("200 OK", ANSWER).await;
    test.hooks.set_success(Err(refusal()));
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-image-failure"),
        String::from("set"),
    )]));
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_refused(&exchange);
    // _handle_llm_api_exception runs the headers hook over no response, and its headers reach the error
    assert_eq!(
        header_of(&exchange.headers, "x-image-failure").as_deref(),
        Some("set")
    );
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!((calls.failures, calls.successes, calls.headers), (1, 1, 1));
}

// openai_error_param turns the text str(None) wrote back into null and keeps a named param
#[rstest]
#[case::written_none("None", JsonValue::Null)]
#[case::named("prompt", JsonValue::String(String::from("prompt")))]
#[tokio::test]
async fn proxy_hooks_generation_post_call_proxy_exception_answers_its_param(
    #[case] param: &str,
    #[case] answered: JsonValue,
) {
    let (app, _state, test, upstream) = gateway("200 OK", ANSWER).await;
    let exception = ProxyException::new(ProxyExceptionInit {
        message: String::from("the image is blocked"),
        error_type: String::from("auth_error"),
        param: Some(param.to_owned()),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    test.hooks
        .set_success(Err(ProxyHookError::Proxy(Box::new(exception))));
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 403, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["type"], "auth_error");
    assert_eq!(body["error"].get("param"), Some(&answered));
    assert_eq!(body["error"]["code"], "403");
    assert_eq!(body["error"]["message"], "the image is blocked");
}

// a post-call hook that records its guardrail and writes a hidden header from the deployment id it was handed
fn install_writing(test: &TestProxyLogging, metadata: &str) {
    let writing = WritingHooks {
        wait_for_log: None,
        inner: Arc::clone(&test.hooks),
        metadata: serde_json::from_str(metadata).unwrap(),
    };
    install_hooks_service(&test.logging, Arc::new(writing));
}

#[tokio::test]
async fn proxy_hooks_generation_keeps_the_post_call_hooks_data_for_its_headers() {
    let (app, _state, test, upstream) = gateway("200 OK", ANSWER).await;
    install_writing(&test, r#"{"applied_guardrails": ["image-guard"]}"#);
    let exchange = exchanged(app, posted("/v1/images/generations", GENERATION), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    let applied = header_of(&exchange.headers, "x-litellm-applied-guardrails");
    assert_eq!(applied.as_deref(), Some("image-guard"));
    // the generation handler spreads no additional_headers into its custom headers
    assert_eq!(header_of(&exchange.headers, "x-hooked-model-id"), None);
    let deployment = header_of(&exchange.headers, "x-headers-model-id");
    assert!(deployment.is_some());
    assert_eq!(
        deployment,
        header_of(&exchange.headers, "x-litellm-model-id")
    );
    assert!(
        !exchange.body.contains("_hidden_params"),
        "{}",
        exchange.body
    );
}

#[tokio::test]
async fn proxy_hooks_edit_answers_the_hooks_hidden_header_and_guardrail_information() {
    let (app, _state, test, upstream) = gateway("200 OK", ANSWER).await;
    let recorded = r#"{"applied_guardrails": ["image-guard"], "include_guardrail_response": true,
        "standard_logging_guardrail_information": [{"guardrail_name": "image-guard", "match": "secret"}]}"#;
    install_writing(&test, recorded);
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_eq!(exchange.status.as_u16(), 200, "{}", exchange.body);
    let applied = header_of(&exchange.headers, "x-litellm-applied-guardrails");
    assert_eq!(applied.as_deref(), Some("image-guard"));
    let hooked = header_of(&exchange.headers, "x-hooked-model-id");
    assert!(hooked.is_some());
    assert_eq!(hooked, header_of(&exchange.headers, "x-litellm-model-id"));
    // the headers callback read the deployment from the hidden params the client body never carries
    assert_eq!(header_of(&exchange.headers, "x-headers-model-id"), hooked);
    let api_base = header_of(&exchange.headers, "x-headers-api-base");
    assert_eq!(
        api_base,
        header_of(&exchange.headers, "x-litellm-model-api-base")
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(
        body["guardrail_information"][0]["guardrail_name"],
        "image-guard"
    );
    assert!(body.get("_hidden_params").is_none());
    assert!(!exchange.body.contains("secret"), "{}", exchange.body);
}

#[tokio::test]
async fn proxy_hooks_edit_call_failure_runs_the_failure_hook_once() {
    let (app, state, test, upstream) = gateway("429 Too Many Requests", PROVIDER_LIMIT).await;
    let exchange = exchanged(app, edit_posted(), upstream).await;
    assert_eq!(exchange.status.as_u16(), 429, "{}", exchange.body);
    drain_tasks(&state).await;
    let calls = test.hooks.calls();
    assert_eq!(calls.during, [HookCallType::Known(CallType::AimageEdit)]);
    assert_eq!((calls.failures, calls.successes), (1, 0));
}
