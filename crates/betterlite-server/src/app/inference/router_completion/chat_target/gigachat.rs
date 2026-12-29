use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatStreamAnswer,
};
use betterlite_http::gigachat_tokens::authenticator::ACCESS_TOKEN_VARIABLE;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::{ChatRequest, client_mock, execution::ChatError};
use betterlite_openai::gigachat_utils::{environment_base, get_api_base};
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::regional_host_dispatch::gigachat::completion_key;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::routes::chat::streaming::{ChatCalls, recovery};
use crate::routes::completions::streaming::{StreamRoute, StreamUsage, provider_stream};
use crate::server::chat_setup::provider_call::{Runtimes, answer_chat};
use crate::server::error::chat_failure;
use crate::state::{ServerState, regional_runtime};

mod tests;

// Each regional runtime owns its uploaders for life, with up to 1024 file IDs per uploader.
const CAPACITY: usize = 16;

type UploadSlot = Arc<OnceLock<regional_runtime::Slot>>;

pub(in crate::app::inference::router_completion) struct DirectGigachat {
    calls: Arc<ChatCalls>,
    state: Weak<ServerState>,
    model_id: String,
    entries: Mutex<IndexMap<String, UploadSlot>>,
}

impl DirectGigachat {
    pub(in crate::app::inference::router_completion) fn new(
        state: &Arc<ServerState>,
        calls: Arc<ChatCalls>,
    ) -> Self {
        // The gateway also looks up mocks and TLS policies by ID.
        let mut model_id = String::from("direct-gigachat");
        while calls
            .executor
            .deployments
            .iter()
            .any(|row| row.model_id == model_id)
        {
            model_id.push(':');
        }
        Self {
            calls,
            state: Arc::downgrade(state),
            model_id,
            entries: Mutex::default(),
        }
    }

    fn slot(&self, key: &str) -> UploadSlot {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = entries.get(key) {
            return Arc::clone(kept);
        }
        if entries.len() >= CAPACITY {
            entries.shift_remove_index(0);
        }
        let fresh = Arc::new(OnceLock::new());
        entries.insert(key.to_owned(), Arc::clone(&fresh));
        fresh
    }

    async fn uploads(
        &self,
        call: &mut ChatCallInput<'_>,
    ) -> Result<Option<Arc<RegionalRuntime>>, ChatFailure> {
        call.deployment.model_id.clone_from(&self.model_id);
        let permission = self.calls.executor.mock.permission;
        if permission.allow_client_mock_response
            && !matches!(
                client_mock(&call.request.passthrough, permission),
                Ok((None, None))
            )
        {
            return Ok(None);
        }
        let state = self.state.upgrade().ok_or_else(|| ChatFailure::Internal {
            message: String::from("the server has stopped"),
        })?;
        let key = upload_key(&state, &mut call.deployment)
            .await
            .map_err(|_error| ChatFailure::Internal {
                message: String::from("GigaChat could not read its upload credentials"),
            })?;
        // Build outside the cache lock so other credentials can use their uploaders concurrently.
        let entry = self.slot(&key);
        let slot = entry.get_or_init(|| regional_runtime::Slot::new(&state.config, &state.shared));
        let runtime = slot
            .runtime
            .as_ref()
            .map_err(|error| ChatFailure::Internal {
                message: error.to_string(),
            })?;
        Ok(Some(Arc::clone(runtime)))
    }

    fn runtimes<'call>(
        &'call self,
        call: &ChatCallInput<'call>,
        regional: &'call Arc<RegionalRuntime>,
    ) -> Runtimes<'call> {
        Runtimes {
            regional: Some(regional),
            azure: &self.calls.azure,
            logging: call.logging,
            system_messages_first: self.calls.system_messages_first,
            anthropic: None,
            self_hosted: None,
            subscription: None,
            legacy: None,
        }
    }
}

async fn upload_key(
    state: &ServerState,
    deployment: &mut ChatDeployment,
) -> Result<String, SecretLookupError> {
    let secrets = &state.shared.live_secrets;
    let settings = &state.config.sections.regional_host_keys;
    deployment.api_key = completion_key(secrets, deployment.api_key.as_ref(), settings).await?;
    if deployment.api_base.is_empty() {
        let base = environment_base(secrets, None).await?;
        deployment.api_base = get_api_base(None, base.as_deref());
    }
    let token = secrets.secret_str(ACCESS_TOKEN_VARIABLE).await?;
    let digest = |secret: &SecretString| hash_token(secret.expose_secret());
    let key = deployment.api_key.as_ref().map_or_else(String::new, digest);
    let bearer = token.as_ref().map_or_else(String::new, digest);
    let base = hash_token(&deployment.api_base);
    Ok(format!("{base}:{key}:{bearer}"))
}

#[async_trait]
impl ChatCall for DirectGigachat {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        self.calls.prepare(request)
    }

    async fn complete(
        &self,
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        if let Some(regional) = self.uploads(&mut call).await? {
            let runtimes = self.runtimes(&call, &regional);
            let answered = answer_chat(
                &self.calls.executor,
                call.request,
                &call.deployment,
                control,
                runtimes,
            )
            .await
            .map_err(chat_failure)?;
            buffered(&self.calls, call.request.model.as_deref(), answered).await
        } else {
            self.calls.complete(call, control).await
        }
    }

    async fn stream(
        &self,
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        let Some(regional) = self.uploads(&mut call).await? else {
            return self.calls.stream(call, control).await;
        };
        let route = StreamRoute {
            usage: StreamUsage::Chat,
            runtimes: self.runtimes(&call, &regional),
        };
        let start = Instant::now();
        let (result, upstream_headers) = provider_stream(
            &self.calls.executor,
            &call.deployment,
            call.request,
            control,
            route,
        )
        .await
        .map_err(chat_failure)?;
        let OperationResult::Regional(RegionalResult::Stream(body)) = result else {
            return Err(ChatFailure::Mismatched);
        };
        Ok(ChatStreamAnswer {
            body,
            upstream_headers,
            upstream_time: start.elapsed(),
        })
    }
}

async fn buffered(
    calls: &ChatCalls,
    client_model: Option<&str>,
    answered: (OperationResult, HeaderMap, Duration),
) -> Result<ChatCompletionAnswer, ChatFailure> {
    let (result, headers, upstream_time) = answered;
    let (reply, upstream_headers) =
        recovery::completed(calls, result, headers, client_model).await?;
    let body = serde_json::to_vec(&reply)
        .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
    Ok(ChatCompletionAnswer {
        body,
        upstream_headers,
        upstream_time,
    })
}
