#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::resource_sdk_settings::Raw;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelError;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_core::api::fine_tuning_read::FineTuningReadError;
use betterlite_core::api::resource_sdk_settings::live_chains::LiveChainError;
use betterlite_core::api::resource_sdk_settings::timeout::TimeoutError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::error::FineTuneError;
use betterlite_provider::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use url::Url;

use super::super::error::{Failure, Raised, WireError};
use super::super::register as register_tuning;
use super::SettingsWire;
use super::failures::{TuningFailure, class_for, provider_failure, wire_failure};
use crate::completion::register as register_completion;

fn failure_of(raised: Raised) -> Failure {
    match raised {
        Raised::Failure(failure) => *failure,
        Raised::Python(error) => panic!("expected a LiteLLM failure, got {error}"),
    }
}

fn json_error() -> serde_json::Error {
    serde_json::from_str::<Json>("{").expect_err("the text is not JSON")
}

fn python_error(value: Raised) -> PyErr {
    let Raised::Python(error) = value else {
        panic!("the failure is a Python error");
    };
    *error
}

#[test]
fn request_settings_take_the_environment() {
    let wire: SettingsWire =
        serde_json::from_str(r#"{"api_base":"http://call/v1"}"#).expect("the settings parse");
    let mut environment = BTreeMap::new();
    environment.insert("OPENAI_API_KEY".to_owned(), "sk-env".to_owned());
    environment.insert("OPENAI_BASE_URL".to_owned(), "http://env/v1".to_owned());
    environment.insert("AZURE_API_VERSION".to_owned(), String::new());
    let settings = Raw { settings: wire.raw }.convert(&environment).unwrap();
    assert_eq!(settings.api_base.as_deref(), Some("http://call/v1"));
    assert_eq!(settings.openai_base_url.as_deref(), Some("http://env/v1"));
    assert_eq!(settings.azure_api_version.as_deref(), Some(""));
    assert_eq!(
        settings
            .openai_api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some("sk-env".to_owned())
    );
}

#[test]
fn request_register_adds_the_family() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "probe").unwrap();
        register_completion(&module).unwrap();
        register_tuning(&module).unwrap();
        assert!(module.hasattr("NativeTuningSession").unwrap());
        assert!(module.hasattr("NativeTuningError").unwrap());
        assert!(module.hasattr("NativeError").unwrap());
    });
}

#[test]
fn error_provider_status_keeps_the_class_and_the_body() {
    let body = serde_json::from_str::<Json>(
        r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#,
    )
    .unwrap();
    let mut headers = BTreeMap::new();
    headers.insert("retry-after".to_owned(), "1".to_owned());
    let failure = provider_failure(429, body.clone(), headers.clone());
    assert_eq!(failure.kind, "RateLimitError");
    assert_eq!(failure.status_code, Some(429));
    assert_eq!(failure.message, "slow down");
    assert_eq!(failure.body, Some(body));
    assert_eq!(failure.headers, headers);
}

#[test]
fn error_a_body_without_a_message_keeps_an_empty_one() {
    let failure = provider_failure(500, Json::Text("oops".to_owned()), BTreeMap::new());
    assert_eq!(failure.kind, "InternalServerError");
    assert_eq!(failure.message, "");
    assert_eq!(failure.body, Some(Json::Text("oops".to_owned())));
}

#[test]
fn error_conflict_and_unknown_statuses_are_api_errors() {
    assert_eq!(class_for(400), "BadRequestError");
    assert_eq!(class_for(401), "AuthenticationError");
    assert_eq!(class_for(403), "PermissionDeniedError");
    assert_eq!(class_for(404), "NotFoundError");
    assert_eq!(class_for(409), "APIError");
    assert_eq!(class_for(422), "UnprocessableEntityError");
    assert_eq!(class_for(429), "RateLimitError");
    assert_eq!(class_for(500), "InternalServerError");
    assert_eq!(class_for(503), "InternalServerError");
    assert_eq!(class_for(418), "APIError");
}

#[test]
fn error_unsupported_provider_is_a_bad_request() {
    let raised = Raised::from(TuningFailure::Create(FineTuningCreateError::Unsupported {
        provider: "bedrock".to_owned(),
    }));
    let failure = failure_of(raised);
    assert_eq!(failure.kind, "BadRequestError");
    assert_eq!(failure.status_code, Some(400));
    assert_eq!(failure.model.as_deref(), Some("n/a"));
    assert_eq!(failure.llm_provider.as_deref(), Some("bedrock"));
    assert_eq!(
        failure.message,
        "LiteLLM doesn't support bedrock for 'create_batch'. Only 'openai' is supported."
    );
    assert_eq!(
        failure.body,
        Some(Json::Text("Unsupported provider".to_owned()))
    );
}

#[test]
fn error_missing_credentials_name_the_environment_variable() {
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::MissingOpenAiKey,
    )));
    assert_eq!(failure.kind, "Exception");
    assert!(failure.message.starts_with("Missing credentials."));
    assert!(failure.message.contains("OPENAI_API_KEY"));
    assert!(failure.message.contains("OPENAI_ADMIN_KEY"));
    let azure_failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::MissingAzureKey,
    )));
    assert_eq!(azure_failure.kind, "Exception");
    assert!(azure_failure.message.starts_with("Missing credentials."));
    assert!(azure_failure.message.contains("AZURE_OPENAI_API_KEY"));
}

#[test]
fn error_a_decode_failure_is_a_validation_error() {
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Decode {
            source: FineTuneError::Decode {
                source: json_error(),
            },
        },
    )));
    assert_eq!(failure.kind, "APIResponseValidationError");
}

#[test]
fn error_a_transport_failure_is_a_connection_error() {
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Transport {
            source: Box::new(TransportError::Closed),
        },
    )));
    assert_eq!(failure.kind, "APIConnectionError");
}

#[test]
fn error_a_missing_azure_base_is_a_python_value_error() {
    Python::initialize();
    Python::attach(|py| {
        let base = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::MissingAzureBase,
        )));
        assert!(base.is_instance_of::<PyValueError>(py));
    });
}

#[test]
fn error_a_job_id_failure_is_a_python_value_error() {
    Python::initialize();
    Python::attach(|py| {
        let dot = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::JobId(HttpError::DotSegment {
                field_name: "job_id".to_owned(),
            }),
        )));
        assert!(dot.is_instance_of::<PyValueError>(py));
        let empty = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::JobId(HttpError::Required {
                field_name: "job_id".to_owned(),
            }),
        )));
        assert!(empty.is_instance_of::<PyValueError>(py));
    });
}

#[test]
fn error_an_unknown_wire_failure_is_an_exception() {
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Url {
            source: Url::parse("::").expect_err("the text has no scheme"),
        },
    )));
    assert_eq!(failure.kind, "Exception");
}

#[test]
fn error_vertex_names_the_task() {
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Vertex,
    )));
    assert_eq!(failure.kind, "Exception");
    assert!(failure.message.contains("B1384"));
}

#[test]
fn error_timeout_and_data_are_python_value_errors() {
    Python::initialize();
    Python::attach(|py| {
        let create_timeout = python_error(Raised::from(TuningFailure::Create(
            FineTuningCreateError::Timeout(TimeoutError::NonFinite),
        )));
        assert!(create_timeout.is_instance_of::<PyValueError>(py));
        let create_data = python_error(Raised::from(TuningFailure::Create(
            FineTuningCreateError::Data(json_error()),
        )));
        assert!(create_data.is_instance_of::<PyValueError>(py));
        let read_timeout = python_error(Raised::from(TuningFailure::Read(
            FineTuningReadError::Timeout(TimeoutError::NonFinite),
        )));
        assert!(read_timeout.is_instance_of::<PyValueError>(py));
        let cancel_timeout = python_error(Raised::from(TuningFailure::Cancel(
            FineTuningCancelError::Timeout(TimeoutError::NonFinite),
        )));
        assert!(cancel_timeout.is_instance_of::<PyValueError>(py));
    });
}

#[test]
fn error_read_failures_keep_their_class() {
    let failure = failure_of(Raised::from(TuningFailure::Read(
        FineTuningReadError::UnsupportedList {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(failure.kind, "BadRequestError");
    assert!(failure.message.contains("'create_batch'"));
    let retrieve_failure = failure_of(Raised::from(TuningFailure::Read(
        FineTuningReadError::UnsupportedRetrieve {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(retrieve_failure.kind, "BadRequestError");
    assert!(
        retrieve_failure
            .message
            .contains("'retrieve_fine_tuning_job'")
    );
}

#[test]
fn error_page_and_cancel_failures_keep_their_class() {
    let failure = failure_of(Raised::from(TuningFailure::Read(
        FineTuningReadError::Page {
            source: json_error(),
        },
    )));
    assert_eq!(failure.kind, "APIResponseValidationError");
    let cancel_failure = failure_of(Raised::from(TuningFailure::Cancel(
        FineTuningCancelError::Unsupported {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(cancel_failure.kind, "BadRequestError");
    assert_eq!(cancel_failure.status_code, Some(400));
}

#[test]
fn error_a_dispatched_failure_keeps_the_native_class() {
    let failure = failure_of(Raised::from(TuningFailure::Create(
        FineTuningCreateError::Dispatch(FineTuningDispatchError::MissingOpenAiKey),
    )));
    assert_eq!(failure.kind, "Exception");
    let read_failure = failure_of(Raised::from(TuningFailure::Read(
        FineTuningReadError::Dispatch(FineTuningDispatchError::MissingAzureKey),
    )));
    assert_eq!(read_failure.kind, "Exception");
    assert!(read_failure.message.contains("AZURE_OPENAI_API_KEY"));
}

#[rstest]
#[case::create(|error| TuningFailure::Create(FineTuningCreateError::Secret(error)))]
#[case::read(|error| TuningFailure::Read(FineTuningReadError::Secret(error)))]
#[case::cancel(|error| TuningFailure::Cancel(FineTuningCancelError::Secret(error)))]
fn lookup_failure_is_an_exception(#[case] wrap: fn(LiveChainError) -> TuningFailure) {
    let error = LiveChainError {
        name: "AZURE_API_KEY",
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "private-detail".to_owned(),
        },
    };
    let failure = failure_of(Raised::from(wrap(error)));
    assert_eq!(failure.kind, "Exception");
    assert_eq!(failure.status_code, None);
    assert_eq!(failure.body, None);
    assert!(failure.message.contains("AZURE_API_KEY"));
    assert!(!failure.message.contains("private-detail"));
}
