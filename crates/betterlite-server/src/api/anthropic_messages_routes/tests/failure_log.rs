#![cfg(test)]

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use rstest::rstest;

use super::support::{
    CALL_ID, DispatchReply, DuringReply, FakeHooks, Harness, data_with_call_id, harness_with,
    hidden, key, message_body, messages_body, new_events, parts, request, send, settings,
};
use crate::api::anthropic_messages_routes::errors::FailureKind;
use crate::api::anthropic_messages_routes::errors::OrdinaryFailure;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::pipeline::failures::{RouteRequest, generic_error};
use crate::first_byte_sse::ProducedResponse;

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
