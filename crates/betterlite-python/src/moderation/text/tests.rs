#![cfg(test)]

use super::stream::{caught, refused};
use crate::moderation::convert::NativeTextErrorPayload;
use crate::moderation::error::{CallFacts, CallFailure};
use crate::moderation::session::TextSession;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure,
};
use betterlite_openai::text_completion_transport::sdk::{SdkError, StatusError};
use http::HeaderMap;
use rstest::rstest;

const NAMED: CallFacts<'static> = CallFacts {
    model: "together_ai/model",
    provider: "openai",
};
const KEYWORD: &str =
    "Completions.create() got an unexpected keyword argument 'max_completion_tokens'";

fn sdk_error(status: ErrorStatus, message: &str) -> TextCompletionError {
    let source = SdkError::Other {
        message: message.to_owned(),
    };
    TextCompletionError {
        status,
        message: message.to_owned(),
        headers: None,
        source: Box::new(ErrorSource::Sdk(Box::new(source))),
    }
}

fn assert_failure(failure: &CallFailure, kind: &str, status: u16) {
    let payload = NativeTextErrorPayload::from_class(&failure.0);
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(status));
    assert_eq!(payload.model.as_deref(), Some(NAMED.model));
    assert_eq!(payload.llm_provider.as_deref(), Some(NAMED.provider));
}

#[rstest]
#[case::missing(ErrorStatus::Missing, "upstream returned 429", "RateLimitError", 429)]
#[case::explicit(
    ErrorStatus::Code(500),
    "upstream returned 429",
    "InternalServerError",
    500
)]
#[case::plain(ErrorStatus::Missing, "stream failed", "InternalServerError", 500)]
fn iteration_status(
    #[case] status: ErrorStatus,
    #[case] message: &str,
    #[case] kind: &str,
    #[case] code: u16,
) {
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    let failure = caught(&sdk_error(status, message), true, &NAMED, &redactor);
    assert_failure(&failure, kind, code);
}

fn status_error() -> TextCompletionFailure {
    TextCompletionFailure::Raw(SdkError::Status(Box::new(StatusError {
        status: Some(400),
        message: "invalid prompt".to_owned(),
        headers: HeaderMap::new(),
        error_type: Some("invalid_request_error".to_owned()),
        param: Some("prompt".to_owned()),
        code: None,
    })))
}

#[rstest]
#[case::wrapped(
    TextCompletionFailure::Wrapped(sdk_error(ErrorStatus::Missing, KEYWORD)),
    "InternalServerError",
    500
)]
#[case::raw(
    TextCompletionFailure::Raw(SdkError::Other { message: format!("Async{KEYWORD}") }),
    "APIConnectionError",
    500
)]
#[case::status(status_error(), "BadRequestError", 400)]
fn open_failure(#[case] failure: TextCompletionFailure, #[case] kind: &str, #[case] code: u16) {
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    assert_failure(&refused(failure, &NAMED, &redactor), kind, code);
}
