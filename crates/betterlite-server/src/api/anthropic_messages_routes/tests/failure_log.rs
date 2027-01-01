#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use super::support::{
    CALL_ID, DispatchReply, DuringReply, FakeHooks, Harness, data_with_call_id, harness_with,
    hidden, key, message_body, messages_body, new_events, parts, request, send, settings,
};
use crate::alerting::bindings::install;
use crate::api::anthropic_messages_routes::errors::FailureKind;
use crate::api::anthropic_messages_routes::errors::OrdinaryFailure;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::pipeline::failures::{RouteRequest, generic_error};
use crate::app::inference::evals::tests::{
    blocking_guardrail, capture, guardrail_settings, install_guardrail,
};
use crate::first_byte_sse::ProducedResponse;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app, posted};

// the route bridges an openai deployment over chat completions only with this setting
const CHAT_BRIDGE: &str =
    "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n";
const ROUTED: &str =
    r#"{"model":"routed","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
const UPSTREAM_REFUSAL: &str =
    r#"{"error":{"message":"bad input","type":"invalid_request_error","param":null,"code":null}}"#;

fn failing(reply: DispatchReply, during: DuringReply) -> Harness {
    let events = new_events();
    let hooks = FakeHooks::new(Arc::clone(&events), during);
    harness_with(
        reply,
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    )
}

fn served() -> DispatchReply {
    DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: hidden(),
    }
}

#[rstest]
#[case::upstream(DispatchReply::Ordinary { status: Some(500), message: "upstream broke", timeout: None }, DuringReply::Ok, 500_u16)]
#[case::timeout(DispatchReply::Ordinary { status: Some(408), message: "timed out", timeout: Some(1.0_f64) }, DuringReply::Ok, 408_u16)]
#[case::context(DispatchReply::Context { status: 500, message: "summary failed" }, DuringReply::Ok, 500_u16)]
#[case::during_hook(served(), DuringReply::Other("hook failed".to_owned()), 500_u16)]
#[tokio::test]
async fn messages_failure_log_the_hook_gets_the_requests_state(
    #[case] reply: DispatchReply,
    #[case] during: DuringReply,
    #[case] status: u16,
) {
    let harness = failing(reply, during);
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status.as_u16(), status);
    assert_eq!(
        harness.hooks.failure_states(),
        vec![Some(CALL_ID.to_owned())]
    );
}

// the proxy's own hooks, as the mounted route builds them, run the failure hook once for an upstream refusal
#[tokio::test]
async fn messages_failure_log_the_proxy_hooks_run_the_failure_hook() {
    let refusal = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        UPSTREAM_REFUSAL,
    );
    let upstream = serve(refusal, Duration::ZERO).unwrap();
    let (app, state, recorded) =
        hooked_app("openai/gpt-4o-mini", upstream.address, CHAT_BRIDGE).await;
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let seen = record_failures(&state);
    let exchange = exchanged(app, posted(MESSAGES_PATH, ROUTED), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.sent.contains("gpt-4o-mini"), "{}", exchange.sent);
    assert_eq!(recorded.hooks.calls().failures, 1);
    // the call step logged once on the request's state, and the hook was handed that same object
    let logged = seen.call_ids();
    assert_eq!(logged, vec![Some("client-call".to_owned())]);
    let handed = recorded.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let stored = handed[0].details().standard_logging_object.unwrap();
    assert_eq!(stored["litellm_call_id"].as_str(), logged[0].as_deref());
}

#[tokio::test]
async fn messages_failure_log_a_request_without_state_hands_the_hook_none() {
    let harness = failing(served(), DuringReply::Ok);
    let produced = generic_error(
        Arc::clone(&harness.services.pipeline),
        RouteRequest {
            key: key(),
            parts: parts(&[]),
            logging: None,
        },
        data_with_call_id(),
        FailureKind::Ordinary(Box::new(OrdinaryFailure {
            status: 503,
            message: "unavailable".to_owned(),
            error_type: None,
            param: None,
            timeout: None,
        })),
    )
    .await;
    let ProducedResponse::Plain(response) = produced else {
        panic!("expected a plain error answer");
    };
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(harness.hooks.failure_states(), vec![None]);
}

#[rstest]
#[case::real_proxy_only_handler(true)]
#[case::state_before_the_handler(false)]
#[tokio::test]
async fn messages_failure_log_a_pre_call_guardrail_keeps_the_client_call_id(#[case] live: bool) {
    let guardrail = blocking_guardrail();
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let settings = guardrail_settings(guardrail.address);
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, &settings).await;
    if live {
        install(&state).unwrap();
        install_hooks(&state).await.unwrap();
    }
    let classes = state.shared.guardrails.classes.callbacks();
    add_guardrail_callbacks(&state.shared.proxy_logging, classes);
    install_guardrail(&state).await;
    let seen = record_failures(&state);
    let exchange = exchanged(app, posted(MESSAGES_PATH, ROUTED), upstream).await;
    assert_eq!(
        capture(guardrail).await.unwrap().line,
        "POST /beta/litellm_basic_guardrail_api HTTP/1.1"
    );
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.body.contains("eval policy denied"));
    assert!(exchange.sent.is_empty());
    drain_tasks(&state).await;
    if live {
        assert_eq!(seen.call_ids(), vec![Some("client-call".to_owned())]);
    } else {
        assert!(seen.call_ids().is_empty());
        let handed = test.hooks.failure_logging();
        assert_eq!(handed.len(), 1);
        let details = handed[0].details();
        assert!(details.first_api_call_start_time.is_none());
        assert!(details.standard_logging_object.is_none());
    }
}

#[tokio::test]
async fn messages_failure_log_a_rejection_before_setup_has_no_state() {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let seen = record_failures(&state);
    let invalid = posted(MESSAGES_PATH, r#"{"model":5,"messages":[]}"#);
    let exchange = exchanged(app, invalid, upstream).await;
    assert_eq!(exchange.status, StatusCode::BAD_REQUEST);
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    assert!(test.hooks.failure_logging().is_empty());
    assert!(seen.call_ids().is_empty());
}
