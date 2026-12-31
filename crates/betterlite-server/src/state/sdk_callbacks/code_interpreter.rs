use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use betterlite_core::routes::CallType as HookCallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::error::RegistryError;
use betterlite_openai::code_execution_records::CodeExecutionToolCall;
use betterlite_openai::code_interpreter_plans::configuration::from_config_yaml;
use betterlite_openai::code_interpreter_plans::dispatch::build_agentic_loop_plan;
use betterlite_openai::code_interpreter_plans::gate::{GateRequest, should_run_agentic_loop};
use betterlite_openai::code_interpreter_plans::initialization::InterceptionLogger;
use betterlite_openai::code_interpreter_plans::pre_call::{CallType, pre_call_deployment_hook};
use betterlite_openai::code_interpreter_plans::records::CodeExecutionToolCalls;
use betterlite_openai::code_interpreter_plans::request::PlanRequest;
use betterlite_openai::sandbox_lifecycle::cache_operations::{SandboxCache, SystemClock};
use betterlite_openai::sandbox_lifecycle::hooks::{PlanMetadata, SandboxHooks as _};
use betterlite_openai::sandbox_lifecycle::lifecycle::{SandboxProvider, SandboxRegistry as _};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use futures_util::FutureExt as _;
use serde_json::value::{RawValue, to_raw_value};
use tokio::sync::Mutex;

use super::BuildInputs;
use super::list::SdkCallbackEntry;
use sandbox::{DispatchRegistry, NoSandboxConfig, ResolvedTools, ToolRegistry};

pub mod sandbox;
mod tests;

const CALLBACK_NAME: &str = "code_interpreter_interception";
const TOOL_CALLS_KEY: &str = "tool_calls";
// LiteLLM's deployment hook acts on chat and Responses calls only
const INTERCEPTED: [(HookCallType, CallType); 4] = [
    (HookCallType::Completion, CallType::Completion),
    (HookCallType::Acompletion, CallType::Acompletion),
    (HookCallType::Responses, CallType::Responses),
    (HookCallType::Aresponses, CallType::Aresponses),
];

// One logger per process, so a call and its follow-ups share the sandbox container cache
pub struct CodeInterpreterCallback {
    logger: Mutex<InterceptionLogger<NoSandboxConfig>>,
    registry: DispatchRegistry,
    tools: ToolRegistry,
    clock: SystemClock,
}

pub fn build(inputs: &BuildInputs<'_>) -> Result<SdkCallbackEntry, RegistryError> {
    let shared = inputs.shared;
    let sections = &inputs.config.sections;
    let logger = from_config_yaml(
        &sections.code_interpreter_interception,
        Arc::clone(&shared.model_cost.load().catalog),
    );
    let callback = Arc::new(CodeInterpreterCallback {
        logger: Mutex::new(logger),
        registry: DispatchRegistry::new(&shared.http, &shared.environment),
        tools: ToolRegistry {
            entries: sections.sandbox_dispatch.sandbox_tools.clone(),
            secrets: Arc::clone(&shared.secrets),
            environment: shared.environment.clone(),
        },
        clock: SystemClock,
    });
    Ok(SdkCallbackEntry {
        name: CALLBACK_NAME.to_owned(),
        deployment: Some(Arc::<CodeInterpreterCallback>::clone(&callback)),
        agentic: Some(callback),
        pre_request: None,
        search: None,
    })
}

impl CodeInterpreterCallback {
    async fn finish_sandbox(
        &self,
        plan: &AgenticLoopPlan,
        response: Option<&mut Box<RawValue>>,
    ) -> Result<(), AgenticHookError> {
        let metadata = plan_metadata(plan)?;
        let pending = response
            .map(|body| serde_json::from_str(body.get()).map(|parsed| (body, parsed)))
            .transpose()
            .map_err(|error| agentic_error(error.to_string()))?;
        let tools = self.tools.resolved().await;
        // A hook removes at most one entry. Capture its owned parameters synchronously
        // while the cache is locked, then contact the provider after releasing it.
        let cleanup = self.registry.defer_delete();
        let mut logger = self.logger.lock().await;
        let (provider, cache) = Self::sandbox(&cleanup, &mut logger, &tools);
        let suspended = || agentic_error("sandbox cache cleanup suspended".to_owned());
        let merged = match pending {
            Some((body, parsed)) => {
                let hook = provider.post_response_hook(cache, &metadata, parsed);
                Some((body, hook.now_or_never().ok_or_else(suspended)?))
            }
            None => {
                provider
                    .cleanup_hook(cache, &metadata)
                    .now_or_never()
                    .ok_or_else(suspended)?;
                None
            }
        };
        drop(logger);
        if let Some((params, container)) = cleanup.deletion.and_then(OnceLock::into_inner)
            && let Err(error) = self.registry.delete(&params, &container).await
        {
            tracing::error!(%error, "CodeInterpreterInterception: failed to delete sandbox container");
        }
        if let Some((body, value)) = merged {
            *body = to_raw_value(&value).map_err(|error| agentic_error(error.to_string()))?;
        }
        Ok(())
    }

    fn sandbox<'call>(
        registry: &'call DispatchRegistry,
        logger: &'call mut InterceptionLogger<NoSandboxConfig>,
        tools: &'call ResolvedTools,
    ) -> (
        SandboxProvider<'call, NoSandboxConfig, DispatchRegistry, ResolvedTools>,
        &'call mut SandboxCache,
    ) {
        let provider = SandboxProvider {
            sandbox_config: logger.sandbox_config.as_ref(),
            registry,
            tool_registry: tools,
            sandbox_tool_name: logger.sandbox_tool_name.as_deref(),
        };
        (provider, &mut logger.cache)
    }
}

impl CallbackLogger for CodeInterpreterCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }
}

#[async_trait]
impl DeploymentHook for CodeInterpreterCallback {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<HookCallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        let intercepted = call_type.and_then(|requested| {
            INTERCEPTED
                .iter()
                .find_map(|(hook, own)| (*hook == requested).then_some(*own))
        });
        let mut kwargs = serde_json::to_value(&*request)
            .and_then(serde_json::from_value)
            .map_err(|error| hook_error(error.to_string()))?;
        let logger = self.logger.lock().await;
        let rewritten = pre_call_deployment_hook(&*logger, &mut kwargs, intercepted)
            .map_err(|error| hook_error(error.to_string()))?;
        drop(logger);
        // a root request loses the interception markers even when the hook leaves the call alone
        let modified: RequestMap = serde_json::to_value(kwargs)
            .and_then(serde_json::from_value)
            .map_err(|error| hook_error(error.to_string()))?;
        if rewritten {
            return Ok(Some(modified));
        }
        *request = modified;
        Ok(None)
    }
}

#[async_trait]
impl AgenticCallback for CodeInterpreterCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: true,
            cleanup: true,
        }
    }

    async fn should_run_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        let response = serde_json::from_str(call.response.get())
            .map_err(|error| agentic_error(error.to_string()))?;
        let kwargs = serde_json::to_value(call.kwargs)
            .and_then(serde_json::from_value)
            .map_err(|error| agentic_error(error.to_string()))?;
        let request = GateRequest {
            response: &response,
            custom_llm_provider: call.custom_llm_provider,
            kwargs: &kwargs,
        };
        let logger = self.logger.lock().await;
        let detected = should_run_agentic_loop(&*logger, &request);
        drop(logger);
        let Some(CodeExecutionToolCalls { tool_calls }) = detected else {
            return Ok(AgenticGate::default());
        };
        let encoded =
            to_raw_value(&tool_calls).map_err(|error| agentic_error(error.to_string()))?;
        let mut tools = JsonMap::new();
        tools.insert(TOOL_CALLS_KEY.to_owned(), encoded);
        Ok(AgenticGate { run: true, tools })
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        let tool_calls: Vec<CodeExecutionToolCall> = call
            .tools
            .get(TOOL_CALLS_KEY)
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(|error| agentic_error(error.to_string()))?
            .unwrap_or_default();
        let messages = serde_json::to_value(call.messages)
            .map_err(|error| agentic_error(error.to_string()))?;
        let optional_params = serde_json::to_value(call.optional_params)
            .and_then(serde_json::from_value)
            .map_err(|error| agentic_error(error.to_string()))?;
        let kwargs = serde_json::to_value(call.kwargs)
            .and_then(serde_json::from_value)
            .map_err(|error| agentic_error(error.to_string()))?;
        let request = PlanRequest {
            model: call.model,
            messages: &messages,
            optional_params: &optional_params,
            tool_calls: &tool_calls,
            kwargs: &kwargs,
        };
        let resolved = self.tools.resolved().await;
        let mut logger = self.logger.lock().await;
        build_agentic_loop_plan(
            &mut *logger,
            &self.registry,
            &resolved,
            &self.clock,
            &request,
        )
        .await
        .map_err(|error| agentic_error(error.to_string()))
    }

    async fn post_agentic_loop_response(
        &self,
        mut response: Box<RawValue>,
        plan: &AgenticLoopPlan,
        _kwargs: &JsonMap,
    ) -> Result<Box<RawValue>, AgenticHookError> {
        self.finish_sandbox(plan, Some(&mut response)).await?;
        Ok(response)
    }

    async fn agentic_loop_cleanup(
        &self,
        plan: &AgenticLoopPlan,
        _kwargs: &JsonMap,
    ) -> Result<(), AgenticHookError> {
        self.finish_sandbox(plan, None).await
    }
}

fn plan_metadata(plan: &AgenticLoopPlan) -> Result<PlanMetadata, AgenticHookError> {
    serde_json::to_value(&plan.metadata)
        .and_then(serde_json::from_value)
        .map_err(|error| agentic_error(error.to_string()))
}

fn hook_error(message: String) -> HookError {
    HookError::Failed {
        hook: CALLBACK_NAME.to_owned(),
        message,
    }
}

fn agentic_error(message: String) -> AgenticHookError {
    AgenticHookError::Failed {
        callback: CALLBACK_NAME.to_owned(),
        message,
    }
}
