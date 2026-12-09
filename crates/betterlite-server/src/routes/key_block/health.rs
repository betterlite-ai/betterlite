use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_config::sections::mock_response::selection::MockPlan;
use betterlite_config::sections::mock_response::{MockResponse, UsageDefaults};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::mock::chat;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::dynamic_callbacks::resolve::resolve_callback_string;
use betterlite_logging::logging_privacy::callbacks::TrustedCallbacks;
use betterlite_logging::registry::error::RegistryError;
use betterlite_models::model_registration::JsonObject;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::health::{
    HEALTH_MOCK_RESPONSE, HEALTH_MODEL, HealthCapture, HealthCaptureHandle, HealthDependencies,
    HealthProbe, HealthProbeError, HealthProbeRequest, HealthTimer, KeyHealthResponse, key_health,
};
use betterlite_server_management::key_block::ports::CallbackVarDecryptor;
use uuid::Uuid;

use super::deps::KeyBlockState;
use super::failure::{facts, failure_response};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::key_create_caller::CreateCaller;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::tracing_routes::router::unauthenticated;

// B2304 decrypt_callback_vars: only the callback_vars values carry the encrypted prefix
pub(super) struct CipherDecryptor {
    pub(super) cipher: StoredCipher<OsNonces, TracingDiagnostics>,
}

#[async_trait]
impl CallbackVarDecryptor for CipherDecryptor {
    #[cfg_attr(test, mutants::skip)]
    async fn decrypt(&self, metadata: &JsonValue) -> JsonValue {
        transform_callback_vars(metadata, &Transform::Decrypt(&self.cipher))
    }
}

// the root logger's StreamHandler, modelled as the buffers of every health check in flight
pub(super) struct BufferCapture {
    pub(super) buffers: Arc<Mutex<Vec<Arc<Mutex<String>>>>>,
}

impl HealthCapture for BufferCapture {
    #[cfg_attr(test, mutants::skip)]
    fn begin(&self) -> Box<dyn HealthCaptureHandle> {
        let buffer = Arc::new(Mutex::new(String::new()));
        self.buffers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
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
    #[cfg_attr(test, mutants::skip)]
    fn errors(&self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg_attr(test, mutants::skip)]
    fn detach(&self) {
        self.buffers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|buffer| !Arc::ptr_eq(buffer, &self.buffer));
    }
}

// the mock completion, with every LiteLLM callback checked for an adapter this build does not install
pub(super) struct CompletionProbe {
    pub(super) buffers: Arc<Mutex<Vec<Arc<Mutex<String>>>>>,
}

impl CompletionProbe {
    // a root-logger ERROR reaches every handler installed while it is emitted
    #[cfg_attr(test, mutants::skip)]
    fn record(&self, message: &str) {
        let buffers = self.buffers.lock().unwrap_or_else(PoisonError::into_inner);
        for buffer in buffers.iter() {
            let mut errors = buffer.lock().unwrap_or_else(PoisonError::into_inner);
            errors.push_str(message);
            errors.push('\n');
        }
    }
}

#[async_trait]
impl HealthProbe for CompletionProbe {
    #[cfg_attr(test, mutants::skip)]
    async fn probe(&self, request: &HealthProbeRequest<'_>) -> Result<(), HealthProbeError> {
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
            Err(error) => Err(HealthProbeError::Failed {
                message: error.to_string(),
            }),
        }
    }
}

// the key_health probe already rejected every entry without a callback_name
#[cfg_attr(test, mutants::skip)]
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
    #[cfg_attr(test, mutants::skip)]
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
    #[cfg_attr(test, mutants::skip)]
    async fn wait(&self, seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }
}

const HEALTH_FUNCTION: &str = "key_health";

// POST /key/health: the caller's own key metadata decides whether the logging test runs
#[cfg_attr(test, mutants::skip)]
pub(super) async fn health(
    State(state): State<Arc<KeyBlockState>>,
    request: Request<Body>,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let context = request.extensions().get::<AuthContext>().cloned();
    let Some(context) = context else {
        return unauthenticated();
    };
    let source_key = context.principal.source_key.0;
    let Ok(auth) = default_management_auth(source_key.as_ref()) else {
        return authentication_error(&AuthenticationFailure::Invalid);
    };
    let caller = match CreateCaller::from_auth(&auth) {
        Ok(caller) => caller,
        Err(error) => {
            let failure = KeyBlockError::Caller(error);
            return failure_response(&state, &method, path.as_str(), &headers, &failure);
        }
    };
    let metadata = caller.metadata.clone().unwrap_or(JsonValue::Null);
    let outcome = Box::pin(manage_health(&state, &auth, &metadata)).await;
    match outcome {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => failure_response(&state, &method, path.as_str(), &headers, &error),
    }
}

// B865's wrapper around key_health: no alert, no span and no cached key
#[cfg_attr(test, mutants::skip)]
async fn manage_health(
    state: &KeyBlockState,
    auth: &UserAPIKeyAuth,
    metadata: &JsonValue,
) -> Result<KeyHealthResponse, KeyBlockError> {
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name: HEALTH_FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<
        KeyHealthResponse,
        KeyBlockError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        run_health(state, metadata)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    })
    .await
}

#[cfg_attr(test, mutants::skip)]
async fn run_health(
    state: &KeyBlockState,
    metadata: &JsonValue,
) -> Result<KeyHealthResponse, KeyBlockError> {
    let deps = HealthDependencies {
        decryptor: &state.decryptor,
        capture: &state.capture,
        probe: &state.probe,
        timer: &state.timer,
    };
    key_health(metadata, &deps).await
}
