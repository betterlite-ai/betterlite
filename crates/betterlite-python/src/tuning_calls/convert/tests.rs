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
use betterlite_models::decisions::Json;
use betterlite_provider::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::super::error::{Failure, Raised, WireError};
use super::super::register as register_tuning;
use super::SettingsWire;
use super::failures::wire_failure;
use crate::completion::register as register_completion;

fn failure_of(raised: Raised) -> Failure {
    match raised {
        Raised::Failure(failure) => *failure,
        Raised::Python(error) => panic!("expected a LiteLLM failure, got {error}"),
    }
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
fn error_a_provider_class_becomes_the_failure_json() {
    let body = serde_json::from_str::<Json>(
        r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#,
    )
    .unwrap();
    let headers = BTreeMap::from([("retry-after".to_owned(), "1".to_owned())]);
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Provider {
            status: 429,
            body: body.clone(),
            headers: headers.clone(),
        },
    )));
    assert_eq!(failure.kind, "RateLimitError");
    assert_eq!(failure.status_code, Some(429));
    assert_eq!(failure.message, "slow down");
    assert_eq!(failure.body, Some(body));
    assert_eq!(failure.headers, headers);
}

#[test]
fn error_an_unsupported_provider_keeps_its_provider_and_model() {
    let failure = failure_of(Raised::from(TuningFailure::Create(
        FineTuningCreateError::Unsupported {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(failure.kind, "BadRequestError");
    assert_eq!(failure.status_code, Some(400));
    assert_eq!(failure.model.as_deref(), Some("n/a"));
    assert_eq!(failure.llm_provider.as_deref(), Some("bedrock"));
    assert_eq!(
        failure.body,
        Some(Json::Text("Unsupported provider".to_owned()))
    );
}

#[test]
fn error_a_client_failure_is_an_exception() {
    let failure = failure_of(wire_failure(WireError::Client {
        source: HttpError::Required {
            field_name: "api_base".to_owned(),
        },
    }));
    assert_eq!(failure.kind, "Exception");
    assert_eq!(failure.status_code, None);
    assert!(
        failure
            .message
            .starts_with("the outbound http client could not be built")
    );
}

#[test]
fn error_value_errors_stay_python_value_errors() {
    Python::initialize();
    Python::attach(|py| {
        let base = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::MissingAzureBase,
        )));
        assert!(base.is_instance_of::<PyValueError>(py));
        let job_id = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::JobId(HttpError::Required {
                field_name: "job_id".to_owned(),
            }),
        )));
        assert!(job_id.is_instance_of::<PyValueError>(py));
        let timeout = python_error(Raised::from(TuningFailure::Cancel(
            FineTuningCancelError::Timeout(TimeoutError::NonFinite),
        )));
        assert!(timeout.is_instance_of::<PyValueError>(py));
    });
}

#[rstest]
#[case::create(|error| TuningFailure::Create(FineTuningCreateError::Secret(error)))]
#[case::read(|error| TuningFailure::Read(FineTuningReadError::Secret(error)))]
#[case::cancel(|error| TuningFailure::Cancel(FineTuningCancelError::Secret(error)))]
fn lookup_failure_is_an_exception(#[case] wrap: fn(LiveChainError) -> TuningFailure) {
    let error = LiveChainError::Lookup {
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
