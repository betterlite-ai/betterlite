use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{MockResponse, UsageDefaults};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::mock::chat;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::dynamic_callbacks::resolve::resolve_callback_string;
use betterlite_logging::logging_privacy::callbacks::TrustedCallbacks;
use betterlite_logging::registry::error::RegistryError;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::key_block::health::{
    HEALTH_MOCK_RESPONSE, HEALTH_MODEL, HealthCapture, HealthCaptureHandle, HealthProbe,
    HealthProbeRequest, HealthTimer,
};
use betterlite_server_management::key_block::ports::CallbackVarDecryptor;
use uuid::Uuid;

// B2304 decrypt_callback_vars: only the callback_vars values carry the encrypted prefix
pub(super) struct CipherDecryptor {
    pub(super) cipher: StoredCipher<OsNonces, TracingDiagnostics>,
}

#[async_trait]
impl CallbackVarDecryptor for CipherDecryptor {
    async fn decrypt(&self, metadata: &JsonValue) -> JsonValue {
        transform_callback_vars(metadata, &Transform::Decrypt(&self.cipher))
    }
}

// the root logger's StreamHandler, modelled as the buffers of every health check in flight
pub(super) struct BufferCapture {
    pub(super) buffers: Arc<Mutex<Vec<Arc<Mutex<String>>>>>,
}

impl HealthCapture for BufferCapture {
    fn begin(&self) -> Box<dyn HealthCaptureHandle> {
        let buffer = Arc::new(Mutex::new(String::new()));
        self.buffers
            .lock()
            .expect("the capture buffers")
            .push(Arc::clone(&buffer));
        Box::new(CaptureHandle {
            buffer,
            buffers: Arc::clone(&self.buffers),
        })
    }
}

struct CaptureHandle {
    buffer: Arc<Mutex<String>>,
    buffers: Arc<Mutex<Vec<Arc<Mutex<String>>>>>,
}

impl HealthCaptureHandle for CaptureHandle {
    fn errors(&self) -> String {
        self.buffer.lock().expect("the capture buffer").clone()
    }

    fn detach(&self) {
        self.buffers
            .lock()
            .expect("the capture buffers")
            .retain(|buffer| !Arc::ptr_eq(buffer, &self.buffer));
    }
}

// the mock completion, with every LiteLLM callback checked for an adapter this build does not install
pub(super) struct CompletionProbe {
    pub(super) buffers: Arc<Mutex<Vec<Arc<Mutex<String>>>>>,
}

impl CompletionProbe {
    // a root-logger ERROR reaches every handler installed while it is emitted
    fn record(&self, message: &str) {
        let buffers = self.buffers.lock().expect("the capture buffers");
        for buffer in buffers.iter() {
            let mut errors = buffer.lock().expect("the capture buffer");
            errors.push_str(message);
            errors.push('\n');
        }
    }
}

#[async_trait]
impl HealthProbe for CompletionProbe {
    async fn probe(&self, request: &HealthProbeRequest<'_>) -> Result<(), String> {
        for callback in callback_names(request.logging) {
            if let Err(error) =
                resolve_callback_string(callback, &TrustedCallbacks::default(), &UnwiredLoggers)
            {
                self.record(error.to_string().as_str());
            }
        }
        let answer = MockResponse::Text(String::from(HEALTH_MOCK_RESPONSE));
        let plan = MockPlan {
            response: Some(&answer),
            tool_calls: None,
            choice_count: None,
            prompt_tokens: None,
        };
        let id = Uuid::new_v4().to_string();
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0_u64, |elapsed| elapsed.as_secs());
        match chat::response(
            &plan,
            UsageDefaults::default(),
            HEALTH_MODEL,
            id.as_str(),
            created,
        ) {
            Ok(_response) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

// the key_health probe already rejected every entry without a callback_name
fn callback_names(logging: &JsonValue) -> Vec<&str> {
    let JsonValue::Array(entries) = logging else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries {
        if let Some(JsonValue::String(name)) = entry.get("callback_name") {
            names.push(name.as_str());
        }
    }
    names
}

// no logging pipeline is wired into ServerState yet, so every known LiteLLM name reports its adapter missing
struct UnwiredLoggers;

impl LoggerResolver for UnwiredLoggers {
    fn resolve(
        &self,
        name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        if CallbackName::from_name(name).is_some() {
            return Err(RegistryError::UnavailableAdapter {
                name: name.to_owned(),
            });
        }
        Ok(None)
    }
}

// asyncio.sleep(2), which lets the batched callbacks flush
pub(super) struct TokioTimer;

#[async_trait]
impl HealthTimer for TokioTimer {
    async fn wait(&self, seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}
