use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use serde_json::json;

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
        *self.calls.lock().expect("a lock") += 1;
        self.decrypted.clone()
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
        *self.detached.lock().expect("a lock") += 1;
    }
}

impl HealthCapture for FakeCapture {
    fn begin(&self) -> Box<dyn HealthCaptureHandle> {
        *self.began.lock().expect("a lock") += 1;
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
        match &self.error {
            Some(message) => Err(HealthProbeError::Failed {
                message: message.clone(),
            }),
            None => Ok(()),
        }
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

fn logging(names: &[&str]) -> JsonValue {
    JsonValue::Array(
        names
            .iter()
            .map(|name| json!({"callback_name": name}))
            .collect(),
    )
}

fn metadata(logging: &JsonValue) -> JsonValue {
    json!({"logging": logging})
}

#[rstest]
#[case::null_value(json!(null))]
#[case::empty_object(json!({}))]
#[case::other_field(json!({"other": 1}))]
#[tokio::test]
async fn health_no_logging(#[case] value: JsonValue) {
    let world = World::new(metadata(&logging(&["gcs_bucket"])), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("a healthy response");
    assert_eq!(response.key, "healthy");
    assert!(response.logging_callbacks.is_none());
    assert_eq!(world.decryptor.calls(), 0);
    assert!(world.probe.seen().is_none());
}

#[tokio::test]
async fn health_encrypted_and_legacy_metadata() {
    let encrypted = metadata(&json!([{
        "callback_name": "gcs_bucket",
        "callback_vars": {"api_key": "ciphertext-value"},
    }]));
    let plain = metadata(&json!([{
        "callback_name": "gcs_bucket",
        "callback_vars": {"api_key": "plaintext-value"},
    }]));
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
    let value = metadata(&json!([{"callback_vars": {"bucket": "b"}}]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let error = world
        .run(&value)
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

    let null_name = metadata(&json!([{"callback_name": null}]));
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
    let value = metadata(&json!([{"callback_name": ""}]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("an empty name is accepted");
    assert_eq!(response.key, "healthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.callbacks, vec![json!("")]);
    assert!(status.details.ends_with("sent to [''] "));
}

#[tokio::test]
async fn health_mock_request_literals() {
    let value = metadata(&json!([{"callback_name": "gcs_bucket"}]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    world.run(&value).await.expect("the health check runs");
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
    assert_eq!(seen.logging, value["logging"]);
}

#[tokio::test]
async fn health_completion_failure_200() {
    let value = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(
        value.clone(),
        "",
        FakeProbe::failing("callback init failed"),
    );
    let response = world
        .run(&value)
        .await
        .expect("the route still answers 200");
    assert_eq!(response.key, "unhealthy");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(status.status, "unhealthy");
    assert_eq!(status.details, "Logging test failed: callback init failed");
    assert_eq!(status.callbacks, vec![json!("gcs_bucket")]);
    assert!(world.timer.waits().is_empty());
}

#[tokio::test]
async fn health_error_log_200() {
    let value = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(value.clone(), "connection refused\n", FakeProbe::ok());
    let response = world.run(&value).await.expect("the route answers 200");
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
    let value = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("the route answers 200");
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
    let value = metadata(&logging(&["gcs_bucket", "s3"]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    world.run(&value).await.expect("the health check runs");
    assert_eq!(world.timer.waits(), vec![2]);
}

#[tokio::test]
async fn health_capture_cleanup() {
    let value = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(value.clone(), "", FakeProbe::failing("boom"));
    world.run(&value).await.expect("the route answers 200");
    assert_eq!(world.capture.detached(), 1);
}

#[tokio::test]
async fn health_details_redacted() {
    let secret = "sk-live-super-secret-value";
    let value = metadata(&json!([{
        "callback_name": "gcs_bucket",
        "callback_vars": {"api_key": secret},
    }]));
    let failure = format!("the credential {secret} was rejected");
    let world = World::new(value.clone(), "", FakeProbe::failing(failure.as_str()));
    let response = world.run(&value).await.expect("the route answers 200");
    let status = response.logging_callbacks.expect("logging ran");
    assert!(!status.details.contains(secret));
    assert!(status.details.contains("REDACTED"));

    // a value with no known secret shape proves the callback_vars replacement itself
    let plain = "bucket-passphrase-42";
    let value = metadata(&json!([{
        "callback_name": "gcs_bucket",
        "callback_vars": {"api_key": plain},
    }]));
    let failure = format!("the credential {plain} was rejected");
    let world = World::new(value.clone(), "", FakeProbe::failing(failure.as_str()));
    let response = world.run(&value).await.expect("the route answers 200");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.details,
        "Logging test failed: the credential REDACTED was rejected"
    );
}

// an empty callback_vars value is skipped, so it never turns the details into REDACTED text
#[tokio::test]
async fn health_empty_callback_var_ignored() {
    let value = metadata(&json!([{
        "callback_name": "gcs_bucket",
        "callback_vars": {"empty": "", "bucket": "plain-bucket"},
    }]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['gcs_bucket'] "
    );
}

// `for callback in key_logging` on a value that cannot be iterated, with Python's message
#[rstest]
#[case::string(json!("gcs_bucket"), "'str' object has no attribute 'get'")]
#[case::object(json!({"name": "gcs_bucket"}), "'str' object has no attribute 'get'")]
#[case::integer(json!(-1), "'int' object is not iterable")]
#[case::float(json!(1.5), "'float' object is not iterable")]
#[case::boolean(json!(true), "'bool' object is not iterable")]
#[case::null_value(json!(null), "'NoneType' object is not iterable")]
#[tokio::test]
async fn health_logging_not_a_list(#[case] logging_value: JsonValue, #[case] reason: &str) {
    let input = metadata(&logging(&["gcs_bucket"]));
    let world = World::new(json!({"logging": logging_value}), "", FakeProbe::ok());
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
#[case::string_entry(json!("gcs_bucket"), "'str' object has no attribute 'get'")]
#[case::number_entry(json!(2), "'int' object has no attribute 'get'")]
#[case::null_entry(json!(null), "'NoneType' object has no attribute 'get'")]
#[case::list_entry(json!(["gcs_bucket"]), "'list' object has no attribute 'get'")]
#[tokio::test]
async fn health_callback_entry_without_get(#[case] entry: JsonValue, #[case] reason: &str) {
    let input = metadata(&json!([entry]));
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

// duplicates and order survive into both the callbacks list and the details text
#[tokio::test]
async fn health_callback_names_keep_order_and_duplicates() {
    let value = metadata(&json!([
        {"callback_name": "s3"},
        {"callback_name": "gcs_bucket"},
        {"callback_name": "s3"},
    ]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.callbacks,
        vec![json!("s3"), json!("gcs_bucket"), json!("s3")]
    );
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to ['s3', 'gcs_bucket', 's3'] "
    );
}

// Python's repr of each callback_name the healthy details interpolate
#[rstest]
#[case::quote_inside(r#"a'b"c"#, r#"'a\'b"c'"#)]
#[case::escapes("a\\b\nc\rd\te", r#"'a\\b\nc\rd\te'"#)]
#[case::control("\u{1}\u{7f}", r#"'\x01\x7f'"#)]
#[case::space("a b", "'a b'")]
#[tokio::test]
async fn health_callback_name_repr(#[case] name: &str, #[case] displayed: &str) {
    let value = metadata(&json!([{"callback_name": name}]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    let expected = format!(
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to [{displayed}] "
    );
    assert_eq!(status.details, expected);
}

// the source's f-string writes each Python value of the list, not only strings
#[tokio::test]
async fn health_callback_values_render_python_repr() {
    let value = metadata(&json!([
        {"callback_name": "gcs_bucket"},
        {"callback_name": 3},
        {"callback_name": 1.5},
        {"callback_name": true},
        {"callback_name": [1, 2]},
        {"callback_name": {"a": 1}},
    ]));
    let world = World::new(value.clone(), "", FakeProbe::ok());
    let response = world.run(&value).await.expect("a healthy response");
    let status = response.logging_callbacks.expect("logging ran");
    assert_eq!(
        status.details,
        "No logger exceptions triggered, system is healthy. Manually check if logs were sent to [['gcs_bucket', 3, 1.5, True, [1, 2], {'a': 1}] "
    );
}
