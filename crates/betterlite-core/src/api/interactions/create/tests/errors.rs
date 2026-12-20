use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use betterlite_error::error::details::{RateLimitDetails, ResponseDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::facts::MAX_ERROR_TEXT_BYTES;
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_http::interactions::base::RequestFailure;
use betterlite_http::interactions::create::CreateInteractionError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::api::interactions::create::error::{
    ClassScope, InteractionCreateError, InteractionCreateFailure, OperationFailure,
};
use crate::api::interactions::create::tests::fakes::{Operation, OperationError, Plan};
use crate::api::interactions::create::tests::native_request;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureError, FixtureRequest, INTERACTION_BODY, Lookup,
    ResolutionFixture, SyncHarness, fetch_error, long_poll_settings, text,
};
use crate::api::interactions::create::{acreate, create};
use crate::api::responses_create::error::{BridgeError, CreateError};
use crate::api::responses_create_call::error::{AsyncCreateCause, AsyncCreateError};
use crate::api::responses_create_http::error::CreateError as HttpCreateError;
use crate::api::responses_handler::error::InteractionsHandlerError;
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_provider_selection::error::CredentialBoundaryError;
use crate::api::vector_store_http_write::error::BaseLlmException;

type TestFailure = InteractionCreateFailure<FixtureError, OperationError>;

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds")
}

fn error_context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: Some(String::from("gpt-4o")),
        provider: Some(String::from("openai")),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

fn authentication_class() -> ErrorClass {
    ErrorClass::Authentication(Box::new(ResponseDetails::<401>::with_status(
        error_context("denied"),
        Some(401),
    )))
}

fn rate_limit_class() -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: error_context("denied"),
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

fn structured_bad_request_class() -> ErrorClass {
    let mut context = error_context("denied");
    context.body_type = Some(String::from("invalid_request_error"));
    context.body_param = Some(String::from("input"));
    context.body_code = Some(String::from("provider_code"));
    ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(
        context,
        Some(400),
    )))
}

fn assert_timeout_class(class: &ErrorClass) {
    let ErrorClass::Timeout(details) = class else {
        panic!("the transport timeout becomes a timeout class");
    };
    assert_eq!(details.original_status, TimeoutStatus(408));
    assert_eq!(details.context.message, "Connection timed out");
    assert_eq!(details.context.model.as_deref(), Some("default-model-name"));
    assert_eq!(
        details.context.provider.as_deref(),
        Some("litellm-httpx-handler")
    );
}

pub(super) fn delayed_fixture() -> (Serving, String) {
    let serving = serve(
        reply("200 OK", &[], INTERACTION_BODY),
        Duration::from_millis(400),
    )
    .expect("the fixture serves");
    let api_base = format!("http://{}", serving.address);
    (serving, api_base)
}

fn bridge_failure(request: &FixtureRequest) -> TestFailure {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Fail("invalid_request_error: refused"));
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("redaction context"),
        &request.request(),
    ) else {
        panic!("the operation error is wrapped");
    };
    failure
}

#[test]
fn native_sync_transport_timeout_is_classified_as_timeout() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let (serving, api_base) = delayed_fixture();
    harness.set_endpoint(&api_base, "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .request_timeout(0.05_f64);

    let result = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("sync timeout"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the delayed provider times out");
    };
    assert!(matches!(failure.error, InteractionCreateError::Native(_)));
    assert_timeout_class(&failure.class);
    assert_eq!(failure.class.metadata().status_code, 408_u16);
    assert_eq!(failure.model, "gemini-2.5-flash");
    assert_eq!(failure.custom_llm_provider, "gemini");
    let recorded = serving.finish().expect("the fixture exits");
    assert_eq!(recorded.line, "POST /v1beta/interactions HTTP/1.1");
}

#[tokio::test]
async fn native_async_transport_timeout_is_classified_as_timeout() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let (serving, api_base) = delayed_fixture();
    harness.set_endpoint(&api_base, "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .request_timeout(0.05_f64);
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let result = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &Operation::new(),
        String::from("async timeout"),
        &request.request(),
    )
    .await;

    let Err(failure) = result else {
        panic!("the delayed provider times out");
    };
    assert!(matches!(failure.error, InteractionCreateError::Native(_)));
    assert_timeout_class(&failure.class);
    assert_eq!(failure.class.metadata().status_code, 408_u16);
    assert_eq!(failure.model, "gemini-2.5-flash");
    assert_eq!(failure.custom_llm_provider, "gemini");
    serving.finish().expect("the fixture exits");
}

fn assert_redacted_failure(failure: &TestFailure) {
    assert_eq!(
        failure.completion_kwargs.get("api_key"),
        Some(&JsonValue::Text(String::from("REDACTED")))
    );
    let Some(JsonValue::Object(headers)) = failure.completion_kwargs.get("extra_headers") else {
        panic!("the failure context preserves extra headers");
    };
    assert_eq!(
        headers.get("Authorization"),
        Some(&JsonValue::Text(String::from("REDACTED")))
    );
    assert_eq!(
        failure.completion_kwargs.get("tag"),
        Some(&JsonValue::Text(String::from("keep-me")))
    );
    let rendered = format!("{failure:?}");
    assert!(!rendered.contains("sk-live-secret"));
    assert!(!rendered.contains("Bearer auth-secret"));
    assert!(!rendered.contains("nested-secret"));
    assert!(rendered.contains("keep-me"));
    assert!(rendered.contains("trace-1"));
}

#[test]
fn failure_redacts_sensitive_kwargs_and_headers() {
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("api_key", text("sk-live-secret"))
        .kwarg("tag", text("keep-me"))
        .kwarg(
            "metadata",
            Json::Object(IndexMap::from([
                (String::from("token"), text("nested-secret")),
                (String::from("trace"), text("trace-1")),
            ])),
        );
    request.extra_headers.insert(
        String::from("Authorization"),
        String::from("Bearer auth-secret"),
    );

    let failure = bridge_failure(&request);

    assert_redacted_failure(&failure);
}

#[test]
fn failure_debug_masks_unsanitized_fields() {
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    let mut failure = bridge_failure(&request);
    failure.completion_kwargs.insert(
        String::from("api_key"),
        JsonValue::Text(String::from("sk-raw")),
    );
    failure.extra_kwargs.insert(
        String::from("Authorization"),
        JsonValue::Text(String::from("Bearer raw-secret")),
    );
    failure.completion_kwargs.insert(
        String::from("visible"),
        JsonValue::Text(String::from("shown")),
    );

    let rendered = format!("{failure:?}");

    assert!(!rendered.contains("sk-raw"));
    assert!(!rendered.contains("Bearer raw-secret"));
    assert!(rendered.contains("shown"));
}

#[test]
fn sync_bridge_preserves_authentication_class() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Mapped(authentication_class()));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("auth context"),
        &request.request(),
    ) else {
        panic!("the classified failure surfaces");
    };

    assert_eq!(failure.class, authentication_class());
    assert_eq!(operation.calls().len(), 1);
}

#[tokio::test]
async fn async_bridge_preserves_rate_limit_class() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_async(Plan::Mapped(rate_limit_class()));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let Err(failure) = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        String::from("rate context"),
        &request.request(),
    )
    .await
    else {
        panic!("the classified failure surfaces");
    };

    assert_eq!(failure.class, rate_limit_class());
    assert_eq!(operation.calls().len(), 1);
}

#[test]
fn bridge_preserves_structured_bad_request_fields() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Mapped(structured_bad_request_class()));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("structured context"),
        &request.request(),
    ) else {
        panic!("the classified failure surfaces");
    };

    assert_eq!(failure.class, structured_bad_request_class());
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("the structured failure stays a bad request");
    };
    assert_eq!(details.body_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(details.body_param.as_deref(), Some("input"));
    assert_eq!(details.body_code.as_deref(), Some("provider_code"));
}

#[test]
fn create_error_401_preserves_authentication_class() {
    let error = CreateError::Request(HttpCreateError::Provider(BaseLlmException {
        status_code: 401,
        message: String::from("denied"),
        headers: BTreeMap::new(),
        status_code_is_synthesized: false,
    }));

    let class = error.operation_class(&ClassScope {
        provider: "openai",
        model: "gpt-4o",
        redactor: &redactor(),
        credential: None,
    });

    let ErrorClass::Authentication(details) = class else {
        panic!("a 401 provider error stays authentication");
    };
    assert!(details.message.contains("denied"));
    assert_eq!(details.status.0, 401_u16);
    assert_eq!(details.model.as_deref(), Some("gpt-4o"));
    assert_eq!(details.provider.as_deref(), Some("openai"));
}

#[test]
fn async_create_error_causes_keep_their_classes() {
    let redactor = redactor();
    let boundary = CredentialBoundaryError {
        message: String::from("denied"),
        model: String::from("gpt-4o"),
        provider: String::from("openai"),
    };
    let expected_boundary = boundary.class();
    let boundary_error = AsyncCreateError {
        cause: Box::new(AsyncCreateCause::CredentialBoundary(boundary)),
        provider: String::from("openai"),
        model: String::from("gpt-4o"),
    };
    assert_eq!(
        boundary_error.operation_class(&ClassScope {
            provider: "openai",
            model: "gpt-4o",
            redactor: &redactor,
            credential: None,
        }),
        expected_boundary
    );

    let resolution = ResolutionError::MissingProvider {
        model: String::from("custom-model"),
    };
    let expected_message = resolution.to_string();
    let resolution_error = AsyncCreateError {
        cause: Box::new(AsyncCreateCause::ProviderResolution(resolution)),
        provider: String::from("openai"),
        model: String::from("custom-model"),
    };
    let class = resolution_error.operation_class(&ClassScope {
        provider: "openai",
        model: "custom-model",
        redactor: &redactor,
        credential: None,
    });
    let ErrorClass::BadRequest(details) = class else {
        panic!("a provider resolution failure is a bad request");
    };
    assert_eq!(details.message, expected_message);
    assert_eq!(details.status.0, 400_u16);
    assert_eq!(details.model.as_deref(), Some("custom-model"));
    assert_eq!(details.provider.as_deref(), Some(""));
}

#[test]
fn async_create_error_null_response_stays_a_value_error_class() {
    let error = AsyncCreateError {
        cause: Box::new(AsyncCreateCause::NullResponse),
        provider: String::from("openai"),
        model: String::from("gpt-4o"),
    };

    let class = error.operation_class(&ClassScope {
        provider: "openai",
        model: "gpt-4o",
        redactor: &redactor(),
        credential: None,
    });

    let ErrorClass::ApiConnection(details) = class else {
        panic!("a bare ValueError becomes an API connection error");
    };
    assert!(details.message.contains("unexpected None"));
    assert_eq!(details.model.as_deref(), Some("gpt-4o"));
    assert_eq!(details.provider.as_deref(), Some("openai"));
}

#[test]
fn unknown_model_containing_a_timeout_phrase_stays_bad_request() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("Request timed out");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("resolution context"),
        &request.request(),
    ) else {
        panic!("the unknown model fails resolution");
    };

    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("resolution failures are bad requests, not phrase matches");
    };
    assert_eq!(details.status.0, 400_u16);
    assert_eq!(details.model.as_deref(), Some("Request timed out"));
    assert!(details.message.contains("GetLLMProvider Exception"));
    assert!(operation.calls().is_empty());
}

fn unsupported_params() -> CreateError {
    CreateError::Param(ResponsesParametersError::UnsupportedParams {
        provider: String::from("openai"),
        model: String::from("gpt-4o"),
        params: String::from("temperature"),
    })
}

fn assert_unsupported(class: ErrorClass) {
    let ErrorClass::UnsupportedParams(details) = class else {
        panic!("unsupported parameters keep their own class");
    };
    assert!(
        details
            .message
            .contains("does not support parameters: temperature")
    );
    assert_eq!(details.model.as_deref(), Some("gpt-4o"));
    assert_eq!(details.provider.as_deref(), Some("openai"));
}

#[test]
fn create_error_unsupported_params_keeps_its_class() {
    assert_unsupported(unsupported_params().operation_class(&ClassScope {
        provider: "openai",
        model: "gpt-4o",
        redactor: &redactor(),
        credential: None,
    }));
}

#[test]
fn async_create_error_unsupported_params_keeps_its_class() {
    let error = AsyncCreateError {
        cause: Box::new(AsyncCreateCause::Create(unsupported_params())),
        provider: String::from("openai"),
        model: String::from("gpt-4o"),
    };

    assert_unsupported(error.operation_class(&ClassScope {
        provider: "ignored",
        model: "ignored",
        redactor: &redactor(),
        credential: None,
    }));
}

// polls a nonblocking listener so a client that never connects cannot hold the fixture thread forever
fn accept_within(listener: &TcpListener, wait: Duration) -> io::Result<TcpStream> {
    let deadline = Instant::now()
        .checked_add(wait)
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    loop {
        match listener.accept() {
            Ok((stream, _peer)) => return Ok(stream),
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                return Err(io::Error::from(ErrorKind::TimedOut));
            }
            Err(error) => return Err(error),
        }
    }
}

fn body_fixture(missing: usize, pause: Duration) -> (JoinHandle<io::Result<()>>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the fixture binds");
    listener
        .set_nonblocking(true)
        .expect("the listener polls without blocking");
    let api_base = format!(
        "http://{}",
        listener.local_addr().expect("the fixture has an address")
    );
    let server = thread::spawn(move || {
        let mut stream = accept_within(&listener, Duration::from_secs(5))?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut seen = [0_u8; 4096];
        let _read = stream.read(&mut seen)?;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            INTERACTION_BODY.len().saturating_add(missing)
        );
        stream.write_all(head.as_bytes())?;
        stream.flush()?;
        thread::sleep(pause);
        // the timeout case has already hung up by now, so a failed body write is expected there
        let _body = stream.write_all(INTERACTION_BODY.as_bytes());
        Ok(())
    });
    (server, api_base)
}

#[test]
fn native_sync_response_body_timeout_is_classified_as_timeout() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let (server, api_base) = body_fixture(0_usize, Duration::from_millis(400));
    harness.set_endpoint(&api_base, "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .request_timeout(0.1_f64);

    let result = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("slow body"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the delayed body times out");
    };
    assert_timeout_class(&failure.class);
    assert_eq!(failure.class.metadata().status_code, 408_u16);
    server
        .join()
        .expect("the fixture thread exits")
        .expect("the fixture accepts the call");
}

#[test]
fn native_sync_truncated_response_body_is_not_a_timeout() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let (server, api_base) = body_fixture(64_usize, Duration::ZERO);
    harness.set_endpoint(&api_base, "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .request_timeout(5.0_f64);

    let result = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("truncated body"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the truncated body fails");
    };
    let InteractionCreateError::Native(native) = &failure.error else {
        panic!("the truncated body fails inside the native call");
    };
    assert!(matches!(
        native.as_ref(),
        CreateInteractionError::Transport(RequestFailure::Body(_))
    ));
    assert_ne!(failure.class.metadata().status_code, 408_u16);
    server
        .join()
        .expect("the fixture thread exits")
        .expect("the fixture serves the truncated body");
}

#[test]
fn failure_text_hides_a_credential_echoed_by_the_operation() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Fail(
        "rejected Bearer abcdefghij1234567890 by upstream",
    ));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("echoed credential"),
        &request.request(),
    ) else {
        panic!("the operation error is wrapped");
    };

    assert_eq!(failure.to_string(), "the responses call failed");
    let InteractionCreateError::Bridge(wrapper) = &failure.error else {
        panic!("the operation error comes back through the bridge");
    };
    let InteractionsHandlerError::Call(OperationError::Refused(echoed)) = wrapper.as_ref() else {
        panic!("the bridge keeps the operation error as its source");
    };
    assert!(echoed.contains("abcdefghij1234567890"));
    let rendered = format!("{failure:?}");
    assert!(!rendered.contains("abcdefghij1234567890"));
    assert!(rendered.contains("rejected"));
}

#[test]
fn native_failure_hides_the_configured_key_a_provider_echoes() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let serving = serve(
        reply("401 Unauthorized", &[], "denied plainkey42"),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "plainkey42");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("echoed native key"),
        &native_request().request(),
    ) else {
        panic!("the refusing provider fails the call");
    };

    serving.finish().expect("the fixture exits");
    assert!(matches!(failure.error, InteractionCreateError::Native(_)));
    assert!(failure.to_string().contains("denied REDACTED"));
    assert!(!failure.to_string().contains("plainkey42"));
    let ErrorClass::Authentication(details) = &failure.class else {
        panic!("a 401 from the provider is an authentication failure");
    };
    assert_eq!(details.status.0, 401_u16);
    assert!(!format!("{:?}", failure.class).contains("plainkey42"));
    assert!(!format!("{failure:?}").contains("plainkey42"));
}

fn bridge_refusal(api_key: &str) -> TestFailure {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:9/configured", api_key);
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Fail("denied plainkey42"));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("echoed bridge key"),
        &request.request(),
    ) else {
        panic!("the refusing operation fails the call");
    };
    failure
}

#[test]
fn bridge_failure_class_hides_the_configured_key_the_operation_echoes() {
    let failure = bridge_refusal("plainkey42");

    assert!(matches!(failure.error, InteractionCreateError::Bridge(_)));
    let rendered = format!("{:?}", failure.class);
    assert!(rendered.contains("denied REDACTED"));
    assert!(!rendered.contains("plainkey42"));
    assert!(!format!("{failure:?}").contains("plainkey42"));
}

#[test]
fn bridge_failure_with_an_empty_configured_key_keeps_its_text() {
    let failure = bridge_refusal("");

    assert_eq!(failure.to_string(), "the responses call failed");
    let rendered = format!("{:?}", failure.class);
    assert!(rendered.contains("denied plainkey42"));
    assert!(!rendered.contains("REDACTED"));
}

#[test]
fn bridge_failure_scrubs_the_configured_key_from_mapped_body_fields() {
    let mut context = error_context("denied");
    context.body_type = Some(String::from("invalid_request_error"));
    context.body_param = Some(String::from("input plainkey42"));
    context.body_code = Some(String::from("bad_key"));
    let mapped = ErrorClass::BadRequest(Box::new(ResponseDetails::<400>::with_status(
        context,
        Some(400),
    )));
    let resolution = ResolutionFixture::new();
    let resolved = resolution.context();
    let mut harness = SyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:9/configured", "plainkey42");
    let operation = Operation::new().with_sync(Plan::Mapped(mapped));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");

    let Err(failure) = create(
        harness.deps(&resolved),
        &Lookup::new(None),
        &operation,
        String::from("mapped key"),
        &request.request(),
    ) else {
        panic!("the mapped failure surfaces");
    };

    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("the mapped failure stays a bad request");
    };
    assert_eq!(details.body_param.as_deref(), Some("input REDACTED"));
    assert_eq!(details.body_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(details.body_code.as_deref(), Some("bad_key"));
    assert!(!format!("{failure:?}").contains("plainkey42"));
}

// the echoed key starts five bytes before the 16 KiB cut, so a scrub after the cut would leave "plain" behind
fn crossing_message() -> String {
    let mut message = "x".repeat(MAX_ERROR_TEXT_BYTES.saturating_sub(5_usize));
    message.push_str("plainkey42");
    message
}

fn assert_scrubbed_across_the_limit(error: &CreateError) {
    let key = SecretString::from("plainkey42");

    let class = error.operation_class(&ClassScope {
        provider: "openai",
        model: "gpt-4o",
        redactor: &redactor(),
        credential: Some(&key),
    });

    let rendered = format!("{class:?}");
    assert!(rendered.contains("xxxxx"));
    assert!(!rendered.contains("plain"));
}

#[test]
fn create_error_scrubs_an_echoed_key_that_crosses_the_error_text_limit() {
    assert_scrubbed_across_the_limit(&CreateError::Request(HttpCreateError::Provider(
        BaseLlmException {
            status_code: 400,
            message: crossing_message(),
            headers: BTreeMap::new(),
            status_code_is_synthesized: false,
        },
    )));
}

#[test]
fn bridge_error_scrubs_an_echoed_key_that_crosses_the_error_text_limit() {
    assert_scrubbed_across_the_limit(&CreateError::Bridge(BridgeError {
        message: crossing_message(),
    }));
}
