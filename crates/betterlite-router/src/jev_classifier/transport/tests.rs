#![cfg(test)]

use std::error::Error;
use std::time::Duration;

use betterlite_core::api::decisions_send::error::DecisionsSendError;
use betterlite_core::decisions::DecisionsEntryError;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::error::HttpError;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::decisions::{decisions_args, entry_error};
use super::http::transport_error;
use super::{JevDispatch, JevTransportError};
use crate::jev_classifier::wire::{ChoiceType, JevChoiceQuestion};

// the dispatch RouterJevClassifierClient builds for one call, with every field distinguishable
fn jev_dispatch() -> JevDispatch {
    let criteria = IndexMap::from([("cheap".to_owned(), "small tasks".to_owned())]);
    let questions = IndexMap::from([(
        "tier".to_owned(),
        JevChoiceQuestion {
            kind: ChoiceType::Choice,
            instructions: "Pick a tier".to_owned(),
            criteria,
        },
    )]);
    let metadata = IndexMap::from([(
        "internal_call_origin".to_owned(),
        Json::Text("autorouter_classifier".to_owned()),
    )]);
    let session = IndexMap::from([
        (
            "litellm_session_id".to_owned(),
            Json::Text("session-7".to_owned()),
        ),
        (
            "litellm_trace_id".to_owned(),
            Json::Text("trace-9".to_owned()),
        ),
    ]);
    JevDispatch {
        model: "jev-latest".to_owned(),
        state: "api".to_owned(),
        questions,
        timeout: Duration::from_millis(3000),
        metadata,
        proxy_server_request: Json::Object(IndexMap::from([(
            "originating_request_masked".to_owned(),
            Json::Text("masked".to_owned()),
        )])),
        turn_off_message_logging: Some(true),
        session,
    }
}

#[test]
fn decisions_args_carries_the_model_timeout_state_and_metadata() {
    let dispatch = jev_dispatch();
    let args = decisions_args(&dispatch).unwrap();
    assert_eq!(args.model, "jev-latest");
    assert_eq!(args.timeout, Some(Duration::from_millis(3000)));
    assert_eq!(
        args.kwargs.get("state"),
        Some(&Json::Text("api".to_owned()))
    );
    assert_eq!(
        args.kwargs.get("internal_call_origin"),
        Some(&Json::Text("autorouter_classifier".to_owned()))
    );
}

#[test]
fn decisions_args_carries_the_proxy_request_logging_flag_and_session_keys() {
    let dispatch = jev_dispatch();
    let args = decisions_args(&dispatch).unwrap();
    assert_eq!(
        args.kwargs.get("proxy_server_request"),
        Some(&dispatch.proxy_server_request)
    );
    assert_eq!(
        args.kwargs.get("turn_off_message_logging"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        args.kwargs.get("litellm_session_id"),
        Some(&Json::Text("session-7".to_owned()))
    );
    assert_eq!(
        args.kwargs.get("litellm_trace_id"),
        Some(&Json::Text("trace-9".to_owned()))
    );
}

#[test]
fn an_absent_logging_flag_projects_to_null() {
    let mut dispatch = jev_dispatch();
    dispatch.turn_off_message_logging = None;
    let args = decisions_args(&dispatch).unwrap();
    assert_eq!(
        args.kwargs.get("turn_off_message_logging"),
        Some(&Json::Null)
    );
}

#[test]
fn decisions_args_carries_the_typed_questions() {
    let dispatch = jev_dispatch();
    let args = decisions_args(&dispatch).unwrap();
    let Some(Json::Object(questions)) = &args.questions else {
        panic!("the Jev questions must project to an object");
    };
    let Some(Json::Object(question)) = questions.get("tier") else {
        panic!("the tier question must be present");
    };
    assert_eq!(question.get("type"), Some(&Json::Text("choice".to_owned())));
    assert_eq!(
        question.get("instructions"),
        Some(&Json::Text("Pick a tier".to_owned()))
    );
    let Some(Json::Object(criteria)) = question.get("criteria") else {
        panic!("the Jev criteria must project to an object");
    };
    assert_eq!(
        criteria.get("cheap"),
        Some(&Json::Text("small tasks".to_owned()))
    );
}

#[test]
fn a_timeout_entry_error_becomes_a_transport_timeout() {
    let error = DecisionsEntryError::Send(DecisionsSendError::Mapped {
        class: ErrorClass::Timeout(Box::new(TimeoutDetails {
            context: ErrorContext {
                message: "the Jev call timed out".to_owned(),
                model: None,
                provider: None,
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            },
            original_status: TimeoutStatus::default(),
        })),
        message: "the Jev call timed out".to_owned(),
        source: Box::<dyn Error + Send + Sync>::from("the Jev call timed out"),
    });
    assert!(matches!(entry_error(&error), JevTransportError::Timeout));
}

#[test]
fn another_entry_error_becomes_a_transport_failure() {
    let error = DecisionsEntryError::ResponseFormat { format: "openai" };
    assert!(matches!(
        entry_error(&error),
        JevTransportError::Failed { .. }
    ));
}

#[test]
fn an_http_timeout_becomes_a_transport_timeout() {
    assert!(matches!(
        transport_error(HttpError::Timeout),
        JevTransportError::Timeout
    ));
}

#[test]
fn another_http_failure_becomes_a_transport_failure() {
    assert!(matches!(
        transport_error(HttpError::TooLarge { limit: 16 }),
        JevTransportError::Failed { .. }
    ));
}
