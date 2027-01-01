use std::sync::{Arc, PoisonError};

use crate::app::inference::pre_call::pre_call_step;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::step_port::{PreCall as Step, PreCallInput, PreCallOutput};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;
use tokio::sync::RwLock;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::proxy_logging::ports::PreCall;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_openai::openai_base_config::Object as JsonMap;
use opentelemetry::{Context, context::FutureExt as _};

use crate::pre_call_step::step::HookLog;

type Registry = Arc<RwLock<InMemoryPromptRegistry>>;

struct PromptStep {
    inner: Arc<dyn Step<UserAPIKeyAuth>>,
    registry: Registry,
}

#[must_use]
pub(crate) fn prompt_step(server: &Arc<ServerState>) -> Arc<dyn Step<UserAPIKeyAuth>> {
    let inner = pre_call_step(server);
    Arc::new(PromptStep {
        inner,
        registry: Arc::clone(&server.shared.prompts),
    })
}

#[async_trait]
impl Step<UserAPIKeyAuth> for PromptStep {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let context = Context::current_with_value(Arc::clone(&self.registry));
        self.inner.pre_call(input).with_context(context).await
    }
}

// B8393 asks synchronously for the spec and its callback separately. Read both after intake, before its hook runs.
pub(super) struct Selected {
    pub(super) spec: Option<PromptSpec>,
    pub(super) callback: Option<PromptManagementClient>,
}

async fn context_for(data: Option<&JsonMap>) -> Result<Context, ProxyHookError> {
    let context = Context::current();
    let Some(registry) = context.get::<Registry>() else {
        return Ok(context);
    };
    let Some(fields) = data else {
        return Ok(context);
    };
    let Some(id) = fields.get("prompt_id").and_then(JsonValue::as_str) else {
        return Ok(context);
    };
    let raw = fields
        .get("prompt_version")
        .map(transcode)
        .transpose()
        .map_err(|_error| ProxyHookError::Other("invalid prompt_version".to_owned()))?;
    let environment = fields.get("prompt_environment").and_then(JsonValue::as_str);
    let live = registry.read().await;
    let spec = live.resolve_prompt_spec(id, parse_prompt_version(raw.as_ref()), environment);
    let callback = spec
        .as_ref()
        .and_then(|resolved| live.get_prompt_callback_for_prompt(resolved));
    drop(live);
    Ok(context.with_value(Selected { spec, callback }))
}

struct PreCallLog {
    slot: Option<HookLog>,
    state: Option<LoggingState>,
}

impl PreCallLog {
    fn take() -> Self {
        let slot = Context::map_current(|context| context.get::<HookLog>().cloned());
        let state = slot
            .as_ref()
            .and_then(|log| log.0.lock().unwrap_or_else(PoisonError::into_inner).take());
        Self { slot, state }
    }
}

impl Drop for PreCallLog {
    fn drop(&mut self) {
        if let (Some(slot), Some(state)) = (&self.slot, self.state.take()) {
            *slot.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        }
    }
}

pub(crate) async fn run(
    hook: &PreCallHook,
    call: PreCall<'_>,
    mode: PreCallMode,
) -> Result<Option<JsonMap>, ProxyHookError> {
    let mut log = PreCallLog::take();
    let context = context_for(call.data.as_ref()).await?;
    let request = PreCallRequest {
        call_type: call.call_type,
        mode,
        endpoint_type: call.endpoint_type,
        logging: log.state.as_mut(),
    };
    hook.run(Some(call.key), call.data, call.callbacks, request)
        .with_context(context)
        .await
}
