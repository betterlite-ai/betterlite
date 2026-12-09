use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::super::error::{ExceptionClass, KeyBlockError};
use super::super::health::{
    HEALTH_MESSAGE, HEALTH_MOCK_RESPONSE, HEALTH_MODEL, HealthCapture, HealthCaptureHandle,
    HealthDependencies, HealthProbe, HealthProbeError, HealthProbeRequest, HealthTimer, key_health,
};
use super::super::ports::CallbackVarDecryptor;

struct FakeDecryptor {
    decrypted: JsonValue,
    calls: Arc<Mutex<usize>>,
}

impl FakeDecryptor {
    fn new(decrypted: JsonValue) -> Self {
        Self {
            decrypted,
            calls: Arc::new(Mutex::new(0)),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().expect("a lock")
    }
}

#[async_trait]
impl CallbackVarDecryptor for FakeDecryptor {
    async fn decrypt(&self, _metadata: &JsonValue) -> JsonValue {
        let decrypted = self.decrypted.clone();
        {
            let mut calls = self.calls.lock().expect("a lock");
            let next = calls.saturating_add(1);
            *calls = next;
        }
        decrypted
    }
}

struct FakeCapture {
    errors: String,
    began: Arc<Mutex<usize>>,
    detached: Arc<Mutex<usize>>,
}

impl FakeCapture {
    fn new(errors: &str) -> Self {
        Self {
            errors: errors.to_owned(),
            began: Arc::new(Mutex::new(0)),
            detached: Arc::new(Mutex::new(0)),
        }
    }

    fn detached(&self) -> usize {
        *self.detached.lock().expect("a lock")
    }
}

struct CaptureHandle {
    errors: String,
    detached: Arc<Mutex<usize>>,
}

impl HealthCaptureHandle for CaptureHandle {
    fn errors(&self) -> String {
        self.errors.clone()
    }

    fn detach(&self) {
        let mut detached = self.detached.lock().expect("a lock");
        let next = detached.saturating_add(1);
        *detached = next;
    }
}

impl HealthCapture for FakeCapture {
    fn begin(&self) -> Box<dyn HealthCaptureHandle> {
        {
            let mut began = self.began.lock().expect("a lock");
            let next = began.saturating_add(1);
            *began = next;
        }
        Box::new(CaptureHandle {
            errors: self.errors.clone(),
            detached: Arc::clone(&self.detached),
        })
    }
}

#[derive(Clone)]
struct Seen {
    model: String,
    message: String,
    mock_response: String,
    logging: JsonValue,
}

struct FakeProbe {
    error: Option<String>,
    seen: Arc<Mutex<Option<Seen>>>,
}

impl FakeProbe {
    fn ok() -> Self {
        Self {
            error: None,
            seen: Arc::new(Mutex::new(None)),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            error: Some(message.to_owned()),
            seen: Arc::new(Mutex::new(None)),
        }
    }

    fn seen(&self) -> Option<Seen> {
        self.seen.lock().expect("a lock").clone()
    }
}

#[async_trait]
impl HealthProbe for FakeProbe {
    async fn probe(&self, request: &HealthProbeRequest<'_>) -> Result<(), HealthProbeError> {
        *self.seen.lock().expect("a lock") = Some(Seen {
            model: request.model.to_owned(),
            message: request.message.to_owned(),
            mock_response: request.mock_response.to_owned(),
            logging: request.logging.clone(),
        });
        self.error.as_ref().map_or(Ok(()), |message| {
            Err(HealthProbeError::Failed {
                message: message.clone(),
            })
        })
    }
}

struct FakeTimer {
    waits: Arc<Mutex<Vec<u64>>>,
}

impl FakeTimer {
    fn new() -> Self {
        Self {
            waits: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn waits(&self) -> Vec<u64> {
        self.waits.lock().expect("a lock").clone()
    }
}

#[async_trait]
impl HealthTimer for FakeTimer {
    async fn wait(&self, seconds: u64) {
        self.waits.lock().expect("a lock").push(seconds);
    }
}

struct World {
    decryptor: FakeDecryptor,
    capture: FakeCapture,
    probe: FakeProbe,
    timer: FakeTimer,
}

impl World {
    fn new(decrypted: JsonValue, capture_errors: &str, probe: FakeProbe) -> Self {
        Self {
            decryptor: FakeDecryptor::new(decrypted),
            capture: FakeCapture::new(capture_errors),
            probe,
            timer: FakeTimer::new(),
        }
    }

    async fn run(
        &self,
        metadata: &JsonValue,
    ) -> Result<super::super::health::KeyHealthResponse, KeyBlockError> {
        let deps = HealthDependencies {
            decryptor: &self.decryptor,
            capture: &self.capture,
            probe: &self.probe,
            timer: &self.timer,
        };
        key_health(metadata, &deps).await
    }
}

// the JSON text is the fixture's own content: parsing it keeps every scalar's type explicit
fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON value")
}

fn row(fields: &[(&str, JsonValue)]) -> JsonValue {
    let mut map = JsonMap::new();
    for (key, field) in fields {
        map.insert(String::from(*key), field.clone());
    }
    JsonValue::Object(map)
}

fn named_callback(name: &str) -> JsonValue {
    row(&[("callback_name", JsonValue::String(name.to_owned()))])
}

fn logging(names: &[&str]) -> JsonValue {
    let entries: Vec<JsonValue> = names.iter().map(|name| named_callback(*name)).collect();
    JsonValue::Array(entries)
}

fn metadata(logging: &JsonValue) -> JsonValue {
    row(&[("logging", logging.clone())])
}

// a callback entry whose callback_vars carry one api_key value
fn callback_vars(name: &str, api_key: &str) -> JsonValue {
    let variables = row(&[("api_key", JsonValue::String(api_key.to_owned()))]);
    row(&[
        ("callback_name", JsonValue::String(name.to_owned())),
        ("callback_vars", variables),
    ])
}

#[rstest]
#[case::null_value(JsonValue::Null)]
#[case::empty_object(value("{}"))]
#[case::other_field(value(r#"{"other": 1}"#))]
#[tokio::test]
async fn health_no_logging(#[case] input: JsonValue) {
    let world = World::new(metadata(&logging(&["gcs_bucket"])), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("a healthy response");
    assert_eq!(response.key, "healthy");
    assert!(response.logging_callbacks.is_none());
    assert_eq!(world.decryptor.calls(), 0);
    assert!(world.probe.seen().is_none());
}

#[tokio::test]
async fn health_encrypted_and_legacy_metadata() {
    let encrypted = metadata(&JsonValue::Array(vec![callback_vars(
        "gcs_bucket",
        "ciphertext-value",
    )]));
    let plain = metadata(&JsonValue::Array(vec![callback_vars(
        "gcs_bucket",
        "plaintext-value",
    )]));
    let world = World::new(plain.clone(), "", FakeProbe::ok());
    world
        .run(&encrypted)
        .await
        .expect("the encrypted vars are decrypted");
    let seen = world.probe.seen().expect("the probe ran");
    assert_eq!(seen.logging, plain["logging"]);

    let legacy = World::new(plain.clone(), "", FakeProbe::ok());
    legacy.run(&plain).await.expect("plaintext passes through");
    assert_eq!(
        legacy.probe.seen().expect("the probe ran").logging,
        plain["logging"]
    );
}

#[tokio::test]
async fn health_missing_callback_name() {
    let input = metadata(&value(r#"[{"callback_vars": {"bucket": "b"}}]"#));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let error = world
        .run(&input)
        .await
        .expect_err("a missing name is a 500");
    assert_eq!(error.class(), ExceptionClass::Proxy);
    let exception = error.proxy_exception().expect("a proxy exception");
    assert_eq!(
        exception.message,
        "Key health check failed: callback_name is required in key_logging"
    );
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "500");
    assert!(world.probe.seen().is_none());

    let null_name = metadata(&value(r#"[{"callback_name": null}]"#));
    let null_world = World::new(null_name.clone(), "", FakeProbe::ok());
    let null_error = null_world
        .run(&null_name)
        .await
        .expect_err("a null name is a 500");
    assert!(
        null_error
            .to_string()
            .contains("callback_name is required in key_logging")
    );
}

#[tokio::test]
async fn health_empty_name() {
    let input = metadata(&value(r#"[{"callback_name": ""}]"#));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("an empty name is accepted");
    assert_eq!(response.key, "healthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.callbacks, vec![JsonValue::String(String::new())]);
    assert!(status.details.ends_with("sent to [''] "));
}

#[tokio::test]
async fn health_mock_request_literals() {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    world.run(&input).await.expect("the health check runs");
    let seen = world.probe.seen().expect("the probe ran");
    assert_eq!(seen.model, HEALTH_MODEL);
    assert_eq!(seen.model, "openai/litellm-key-health-test");
    assert_eq!(seen.message, HEALTH_MESSAGE);
    assert_eq!(
        seen.message,
        "Hello, this is a test from litellm /key/health. No LLM API call was made for this"
    );
    assert_eq!(seen.mock_response, HEALTH_MOCK_RESPONSE);
    assert_eq!(seen.mock_response, "test response");
    assert_eq!(seen.logging, input["logging"]);
}

#[tokio::test]
async fn health_completion_failure_200() {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(
        input.clone(),
        "",
        FakeProbe::failing("callback init failed"),
    );
    let response = world
        .run(&input)
        .await
        .expect("the route still answers 200");
    assert_eq!(response.key, "unhealthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.status, "unhealthy");
    assert_eq!(status.details, "Logging test failed: callback init failed");
    assert_eq!(
        status.callbacks,
        vec![JsonValue::String(String::from("gcs_bucket"))]
    );
    assert!(world.timer.waits().is_empty());
}

#[tokio::test]
async fn health_error_log_200() {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(input.clone(), "connection refused\n", FakeProbe::ok());
    let response = world.run(&input).await.expect("the route answers 200");
    assert_eq!(response.key, "unhealthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.status, "unhealthy");
    assert_eq!(
        status.details,
        "Logger exceptions triggered, system is unhealthy: connection refused\n"
    );
    assert_eq!(world.timer.waits(), vec![2]);
    assert_eq!(world.capture.detached(), 1);
}

#[tokio::test]
async fn health_no_error_healthy() {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("the route answers 200");
    assert_eq!(response.key, "healthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.status, "healthy");
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['gcs_bucket'] "
    );
}

#[tokio::test]
async fn health_waits_two_seconds() {
    let input = metadata(&logging(&["gcs_bucket", "s3"]));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    world.run(&input).await.expect("the health check runs");
    assert_eq!(world.timer.waits(), vec![2]);
}

#[tokio::test]
async fn health_capture_cleanup() {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(input.clone(), "", FakeProbe::failing("boom"));
    world.run(&input).await.expect("the route answers 200");
    assert_eq!(world.capture.detached(), 1);
}

#[tokio::test]
async fn health_details_redacted() {
    let secret = "sk-live-super-secret-value";
    let input = metadata(&JsonValue::Array(vec![callback_vars("gcs_bucket", secret)]));
    let failure = format!("the credential {secret} was rejected");
    let world = World::new(input.clone(), "", FakeProbe::failing(failure.as_str()));
    let response = world.run(&input).await.expect("the route answers 200");
    let status = response.logging_callbacks.expect("logging ran");
    assert!(!status.details.contains(secret));
    assert!(status.details.contains("REDACTED"));

    // a value with no known secret shape proves the callback_vars replacement itself
    let plain = "bucket-passphrase-42";
    let plain_input = metadata(&JsonValue::Array(vec![callback_vars("gcs_bucket", plain)]));
    let plain_failure = format!("the credential {plain} was rejected");
    let plain_world = World::new(
        plain_input.clone(),
        "",
        FakeProbe::failing(plain_failure.as_str()),
    );
    let plain_response = plain_world
        .run(&plain_input)
        .await
        .expect("the route answers 200");
    let plain_status = plain_response.logging_callbacks.expect("logging ran");
    assert_eq!(
        plain_status.details,
        "Logging test failed: the credential REDACTED was rejected"
    );
}

// an empty callback_vars value is skipped, so it never turns the details into REDACTED text
#[tokio::test]
async fn health_empty_callback_var_ignored() {
    let input = metadata(&value(
        r#"[{"callback_name": "gcs_bucket", "callback_vars": {"empty": "", "bucket": "plain-bucket"}}]"#,
    ));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['gcs_bucket'] "
    );
}

// `for callback in key_logging` on a value that cannot be iterated, with Python's message
#[rstest]
#[case::string(
    JsonValue::String(String::from("gcs_bucket")),
    "'str' object has no attribute 'get'"
)]
#[case::object(row(&[("name", JsonValue::String(String::from("gcs_bucket")))]), "'str' object has no attribute 'get'")]
#[case::integer(value("-1"), "'int' object is not iterable")]
#[case::float(value("1.5"), "'float' object is not iterable")]
#[case::boolean(JsonValue::Bool(true), "'bool' object is not iterable")]
#[case::null_value(JsonValue::Null, "'NoneType' object is not iterable")]
#[tokio::test]
async fn health_logging_not_a_list(#[case] logging_value: JsonValue, #[case] reason: &str) {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(metadata(&logging_value), "", FakeProbe::ok());
    let error = world
        .run(&input)
        .await
        .expect_err("a non-list logging is a 500");
    let exception = error.proxy_exception().expect("a proxy exception");
    assert_eq!(
        exception.message,
        format!("Key health check failed: {reason}")
    );
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "500");
    assert!(world.probe.seen().is_none());
}

// a list entry without .get: the source's callback.get raises AttributeError by Python type
#[rstest]
#[case::string_entry(
    JsonValue::String(String::from("gcs_bucket")),
    "'str' object has no attribute 'get'"
)]
#[case::number_entry(value("2"), "'int' object has no attribute 'get'")]
#[case::null_entry(JsonValue::Null, "'NoneType' object has no attribute 'get'")]
#[case::list_entry(value(r#"["gcs_bucket"]"#), "'list' object has no attribute 'get'")]
#[tokio::test]
async fn health_callback_entry_without_get(#[case] entry: JsonValue, #[case] reason: &str) {
    let input = metadata(&JsonValue::Array(vec![entry]));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let error = world
        .run(&input)
        .await
        .expect_err("an entry without .get is a 500");
    let exception = error.proxy_exception().expect("a proxy exception");
    assert_eq!(
        exception.message,
        format!("Key health check failed: {reason}")
    );
    assert!(world.probe.seen().is_none());
}

// `for callback in key_logging` over an empty dict or string runs zero times, so the check passes
#[rstest]
#[case::empty_list(value("[]"))]
#[case::empty_string(value(r#""""#))]
#[case::empty_object(value("{}"))]
#[tokio::test]
async fn health_empty_logging_sequence(#[case] logging_value: JsonValue) {
    let input = metadata(&logging_value);
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world
        .run(&input)
        .await
        .expect("an empty sequence iterates zero times");
    assert_eq!(response.key, "healthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert!(status.callbacks.is_empty());
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to [] "
    );
}

// duplicates and order survive into both the callbacks list and the details text
#[tokio::test]
async fn health_callback_names_keep_order_and_duplicates() {
    let input = metadata(&value(
        r#"[{"callback_name": "s3"}, {"callback_name": "gcs_bucket"}, {"callback_name": "s3"}]"#,
    ));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.callbacks,
        vec![
            JsonValue::String(String::from("s3")),
            JsonValue::String(String::from("gcs_bucket")),
            JsonValue::String(String::from("s3")),
        ]
    );
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['s3', 'gcs_bucket', 's3'] "
    );
}

// Python's repr of each callback_name the healthy details interpolate
#[rstest]
#[case::quote_inside(r#"a'b"c"#, r#"'a\'b"c'"#)]
#[case::escapes("a\\b\nc\rd\te", r"'a\\b\nc\rd\te'")]
#[case::control("\u{1}\u{7f}", r"'\x01\x7f'")]
#[case::space("a b", "'a b'")]
#[tokio::test]
async fn health_callback_name_repr(#[case] name: &str, #[case] displayed: &str) {
    let input = metadata(&JsonValue::Array(vec![named_callback(name)]));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    let expected = format!(
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to [{displayed}] "
    );
    assert_eq!(status.details, expected);
}

// the source's f-string writes each Python value of the list, not only strings
#[tokio::test]
async fn health_callback_values_render_python_repr() {
    let input = metadata(&value(
        r#"[{"callback_name": "gcs_bucket"}, {"callback_name": 3}, {"callback_name": 1.5}, {"callback_name": true}, {"callback_name": [1, 2]}, {"callback_name": {"a": 1}}]"#,
    ));
    let world = World::new(input.clone(), "", FakeProbe::ok());
    let response = world.run(&input).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['gcs_bucket', 3, 1.5, True, [1, 2], {'a': 1}] "
    );
}
