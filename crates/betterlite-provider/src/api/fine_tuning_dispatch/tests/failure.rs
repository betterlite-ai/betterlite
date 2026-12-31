#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelError;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_core::api::fine_tuning_read::FineTuningReadError;
use betterlite_core::api::resource_sdk_settings::timeout::TimeoutError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::error::FineTuneError;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_fine_tuning::execution::TuningExecutionError;
use rstest::rstest;
use url::Url;

use super::super::error::{FineTuningDispatchError, ResponseOrigin};
use super::super::failure::{
    FailureView, RaisedClass, TuningFailure, class_for, dispatch_view, failure_view,
};

fn raised_class(view: FailureView) -> RaisedClass {
    match view {
        FailureView::Class(raised) => raised,
        FailureView::ValueError(message) => panic!("expected a LiteLLM class, got {message}"),
    }
}

fn value_error(view: FailureView) -> String {
    let FailureView::ValueError(message) = view else {
        panic!("the failure is not a ValueError");
    };
    message
}

fn json_error() -> serde_json::Error {
    serde_json::from_str::<Json>("{").expect_err("the text is not JSON")
}

#[rstest]
#[case::bad_request(400, "BadRequestError")]
#[case::authentication(401, "AuthenticationError")]
#[case::permission(403, "PermissionDeniedError")]
#[case::not_found(404, "NotFoundError")]
#[case::conflict(409, "APIError")]
#[case::unprocessable(422, "UnprocessableEntityError")]
#[case::rate_limit(429, "RateLimitError")]
#[case::server(500, "InternalServerError")]
#[case::unavailable(503, "InternalServerError")]
#[case::last_server(599, "InternalServerError")]
#[case::teapot(418, "APIError")]
#[case::past_server(600, "APIError")]
fn the_status_names_the_openai_class(#[case] status: u16, #[case] class: &str) {
    assert_eq!(class_for(status), class);
}

#[test]
fn a_provider_status_keeps_the_class_and_the_body() {
    let body = serde_json::from_str::<Json>(
        r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#,
    )
    .unwrap();
    let headers = BTreeMap::from([("retry-after".to_owned(), "1".to_owned())]);
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::Provider {
        origin: ResponseOrigin::Sdk,
        content: Box::default(),
        status: 429,
        body: body.clone(),
        headers: headers.clone(),
    }));
    assert_eq!(raised.class, "RateLimitError");
    assert_eq!(raised.status, Some(429));
    assert_eq!(raised.message, "slow down");
    let response = raised.response.unwrap();
    assert_eq!(response.body, body);
    assert_eq!(response.headers, headers);
    assert_eq!(response.llm_provider, None);
    assert_eq!(response.model, None);
}

#[test]
fn a_body_without_a_message_keeps_an_empty_one() {
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::Provider {
        origin: ResponseOrigin::Sdk,
        content: Box::default(),
        status: 500,
        body: Json::Text("oops".to_owned()),
        headers: BTreeMap::new(),
    }));
    assert_eq!(raised.class, "InternalServerError");
    assert_eq!(raised.message, "");
    assert_eq!(raised.response.unwrap().body, Json::Text("oops".to_owned()));
}

#[test]
fn an_unsupported_provider_is_a_bad_request() {
    let raised = raised_class(failure_view(&TuningFailure::Create(
        FineTuningCreateError::Unsupported {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(raised.class, "BadRequestError");
    assert_eq!(raised.status, Some(400));
    let response = raised.response.unwrap();
    assert_eq!(response.model.as_deref(), Some("n/a"));
    assert_eq!(response.llm_provider.as_deref(), Some("bedrock"));
    assert!(response.headers.is_empty());
    assert_eq!(
        raised.message,
        "LiteLLM doesn't support bedrock for 'create_batch'. Only 'openai' is supported."
    );
    assert_eq!(response.body, Json::Text("Unsupported provider".to_owned()));
}

#[test]
fn missing_credentials_name_the_environment_variable() {
    let openai = raised_class(dispatch_view(&FineTuningDispatchError::MissingOpenAiKey));
    assert_eq!(openai.class, "Exception");
    assert_eq!(openai.status, None);
    assert!(openai.response.is_none());
    assert!(openai.message.starts_with("Missing credentials."));
    assert!(openai.message.contains("OPENAI_API_KEY"));
    assert!(openai.message.contains("OPENAI_ADMIN_KEY"));
    let azure = raised_class(dispatch_view(&FineTuningDispatchError::MissingAzureKey));
    assert_eq!(azure.class, "Exception");
    assert!(azure.message.starts_with("Missing credentials."));
    assert!(azure.message.contains("AZURE_OPENAI_API_KEY"));
}

#[test]
fn a_decode_failure_is_a_validation_error() {
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::Decode {
        source: FineTuneError::Decode {
            source: json_error(),
        },
    }));
    assert_eq!(raised.class, "APIResponseValidationError");
}

#[test]
fn a_transport_failure_is_a_connection_error() {
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::Transport {
        source: Box::new(TransportError::Closed),
    }));
    assert_eq!(raised.class, "APIConnectionError");
    assert_eq!(raised.status, None);
}

#[test]
fn a_missing_azure_base_is_a_value_error() {
    let message = value_error(dispatch_view(&FineTuningDispatchError::MissingAzureBase));
    assert!(message.contains("AZURE_OPENAI_ENDPOINT"), "{message}");
}

#[rstest]
#[case::dot_segment(HttpError::DotSegment { field_name: "job_id".to_owned() })]
#[case::empty(HttpError::Required { field_name: "job_id".to_owned() })]
fn a_job_id_failure_is_a_value_error(#[case] error: HttpError) {
    let expected = error.to_string();
    let message = value_error(dispatch_view(&FineTuningDispatchError::JobId(error)));
    assert_eq!(message, expected);
}

#[test]
fn an_unknown_wire_failure_is_an_exception() {
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::Url {
        source: Url::parse("::").expect_err("the text has no scheme"),
    }));
    assert_eq!(raised.class, "Exception");
}

#[test]
fn a_vertex_tuning_failure_is_an_exception_with_its_text() {
    let raised = raised_class(dispatch_view(&FineTuningDispatchError::VertexTuning {
        source: Box::new(TuningExecutionError::Credentials(
            CredentialCacheError::MissingToken,
        )),
    }));
    assert_eq!(raised.class, "Exception");
    assert!(
        raised
            .message
            .contains("Could not resolve credentials token")
    );
}

#[rstest]
#[case::create_timeout(TuningFailure::Create(FineTuningCreateError::Timeout(
    TimeoutError::NonFinite
)))]
#[case::create_data(TuningFailure::Create(FineTuningCreateError::Data(json_error())))]
#[case::read_timeout(TuningFailure::Read(FineTuningReadError::Timeout(TimeoutError::NonFinite)))]
#[case::cancel_timeout(TuningFailure::Cancel(FineTuningCancelError::Timeout(
    TimeoutError::NonFinite
)))]
fn timeout_and_data_are_value_errors(#[case] failure: TuningFailure) {
    let expected = failure.to_string();
    assert_eq!(value_error(failure_view(&failure)), expected);
}

#[test]
fn read_failures_keep_their_class() {
    let list = raised_class(failure_view(&TuningFailure::Read(
        FineTuningReadError::UnsupportedList {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(list.class, "BadRequestError");
    assert!(list.message.contains("'create_batch'"));
    let retrieve = raised_class(failure_view(&TuningFailure::Read(
        FineTuningReadError::UnsupportedRetrieve {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(retrieve.class, "BadRequestError");
    assert!(retrieve.message.contains("'retrieve_fine_tuning_job'"));
}

#[test]
fn page_and_cancel_failures_keep_their_class() {
    let page = raised_class(failure_view(&TuningFailure::Read(
        FineTuningReadError::Page {
            source: json_error(),
        },
    )));
    assert_eq!(page.class, "APIResponseValidationError");
    let cancel = raised_class(failure_view(&TuningFailure::Cancel(
        FineTuningCancelError::Unsupported {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(cancel.class, "BadRequestError");
    assert_eq!(cancel.status, Some(400));
}

#[test]
fn a_dispatched_failure_keeps_the_wire_class() {
    let create = raised_class(failure_view(&TuningFailure::Create(
        FineTuningCreateError::Dispatch(FineTuningDispatchError::MissingOpenAiKey),
    )));
    assert_eq!(create.class, "Exception");
    let read = raised_class(failure_view(&TuningFailure::Read(
        FineTuningReadError::Dispatch(FineTuningDispatchError::MissingAzureKey),
    )));
    assert_eq!(read.class, "Exception");
    assert!(read.message.contains("AZURE_OPENAI_API_KEY"));
    let cancel = raised_class(failure_view(&TuningFailure::Cancel(
        FineTuningCancelError::Dispatch(FineTuningDispatchError::Provider {
            origin: ResponseOrigin::Sdk,
            content: Box::default(),
            status: 404,
            body: Json::Text(String::new()),
            headers: BTreeMap::new(),
        }),
    )));
    assert_eq!(cancel.class, "NotFoundError");
    assert_eq!(cancel.status, Some(404));
}
