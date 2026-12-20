use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::api::messages_native_call::AnthropicMessagesHandler;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::error::{
    MessagesNativeCallError, NativeMessagesFailure,
};
use betterlite_core::api::messages_native_call::metadata::AnthropicMetadata;
use betterlite_core::api::messages_native_call::records::{
    MessagesForwardCall, MessagesNativeCallInput, MessagesNativeCallResult,
};
use betterlite_core::api::messages_native_call::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
    NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ProviderLookup, ProviderResolution, ResolvedTarget,
};
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::{Value as SerdeValue, json};
use tokio::runtime::Builder;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(drive(input))
    }
}

// The production input plus the scripted seams: the provider lookup, the config selector, the bridge modes and the native answer.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    call: MessagesNativeCallInput,
    resolution: ScriptedResolution,
    #[serde(default)]
    selector: Option<ScriptedConfig>,
    #[serde(default)]
    bridges: BTreeMap<String, Option<String>>,
    #[serde(default)]
    mcp_expands: bool,
    answer: Json,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedResolution {
    model: String,
    provider: String,
    #[serde(default)]
    api_base: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedConfig {
    #[serde(default)]
    uses_provider_api_base: bool,
}

struct Selector(Option<ScriptedConfig>);

impl MessagesConfigSelector<ScriptedConfig> for Selector {
    fn select(&self, _provider: &str, _model: &str) -> Option<ScriptedConfig> {
        self.0
    }
}

struct Resolution {
    model: String,
    provider: String,
    api_base: Option<String>,
}

impl ProviderResolution for Resolution {
    fn resolve(&self, _lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        Some(ResolvedTarget {
            model: self.model.clone(),
            provider: self.provider.clone(),
            api_base: self.api_base.clone(),
        })
    }
}

struct Bridges(BTreeMap<String, Option<String>>);

impl BridgePolicy for Bridges {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: self.0.get(request.model).cloned().flatten(),
            model: request.model.to_owned(),
        })
    }
}

struct IdentityCache;

impl CacheControlHook for IdentityCache {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        Ok(CacheControlOutcome {
            messages: request.messages.to_vec(),
            system: request.system.cloned(),
        })
    }
}

struct Mcp(bool);

impl McpExpansion for Mcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        self.0
    }
}

struct Port {
    answer: Json,
    view: Mutex<Option<SerdeValue>>,
}

#[async_trait]
impl NativeMessagesPort<ScriptedConfig> for Port {
    async fn execute(
        &self,
        call: NativeMessagesCall<ScriptedConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        *lock(&self.view) = Some(call_view(CallRef::Native(&call)));
        Ok(MessagesEntryResult::Response(self.answer.clone()))
    }
}

async fn drive(input: &Input) -> HelperResult {
    let patterns = CandidatePatterns::new().or_value_error()?;
    let runtime = RawCatalog::new();
    let packaged = RawCatalog::new();
    let catalogs = CatalogSources {
        patterns: &patterns,
        runtime: &runtime,
        packaged: &packaged,
    };
    let selector = Selector(input.selector);
    let resolution = Resolution {
        model: input.resolution.model.clone(),
        provider: input.resolution.provider.clone(),
        api_base: input.resolution.api_base.clone(),
    };
    let bridges = Bridges(input.bridges.clone());
    let cache = IdentityCache;
    let mcp = Mcp(input.mcp_expands);
    let port = Port {
        answer: input.answer.clone(),
        view: Mutex::new(None),
    };
    let seams = MessagesNativeCallSeams {
        selector: &selector,
        provider: &resolution,
        bridge: &bridges,
        cache: &cache,
        mcp: &mcp,
        catalogs: &catalogs,
    };
    let outcome = AnthropicMessagesHandler { seams: &seams }
        .anthropic_messages(&input.call, &port)
        .await
        .map_err(|error| failure(&error))?;
    let view = lock(&port.view).take();
    output(outcome, view)
}

fn output(outcome: MessagesNativeCallResult, view: Option<SerdeValue>) -> HelperResult {
    match outcome {
        MessagesNativeCallResult::Chat(call) => {
            Ok(json!({"route": "chat", "call": call_view(CallRef::Forward(&call))}))
        }
        MessagesNativeCallResult::Responses(call) => Ok(json!({
            "route": "responses",
            "call": call_view(CallRef::Forward(&call)),
        })),
        MessagesNativeCallResult::Mcp(expansion) => Ok(json!({
            "route": "mcp",
            "call": call_view(CallRef::Forward(&expansion.call)),
            "container": expansion.container,
        })),
        MessagesNativeCallResult::Mock(message) => Ok(json!({"route": "mock", "message": message})),
        MessagesNativeCallResult::Native(_entry) => {
            let Some(native) = view else {
                return Err(unscripted());
            };
            Ok(json!({"route": "native", "native": native}))
        }
    }
}

#[derive(Clone, Copy)]
enum CallRef<'call> {
    Forward(&'call MessagesForwardCall),
    Native(&'call NativeMessagesCall<ScriptedConfig>),
}

// The arguments a bridge or the MCP loop receives, and the base handler's own arguments.
fn call_view(call: CallRef<'_>) -> SerdeValue {
    match call {
        CallRef::Forward(forward) => json!({
            "model": forward.model,
            "max_tokens": forward.max_tokens,
            "messages": forward.messages,
            "metadata": forward.metadata.as_ref().map(AnthropicMetadata::to_json),
            "stop_sequences": forward.stop_sequences,
            "stream": forward.stream,
            "system": forward.system,
            "temperature": forward.temperature,
            "thinking": forward.thinking,
            "tool_choice": forward.tool_choice,
            "tools": forward.tools,
            "top_k": forward.top_k,
            "top_p": forward.top_p,
            "api_base": forward.api_base,
            "custom_llm_provider": forward.custom_llm_provider,
            "is_async": forward.is_async,
            "kwargs": forward.kwargs,
        }),
        CallRef::Native(native) => json!({
            "model": native.model,
            "params": native.optional_request_params,
            "is_async": native.is_async,
            "api_base": native.resolved_api_base(match &native.target {
                NativeMessagesTarget::Provider(config) => config.uses_provider_api_base,
                NativeMessagesTarget::OpenAiLike { .. } => false,
            }),
            "stream": native.stream,
            "custom_llm_provider": native.custom_llm_provider,
            "messages": native.messages,
            "kwargs": native.kwargs,
        }),
    }
}

fn failure(error: &MessagesNativeCallError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "MessagesNativeCallError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

fn unscripted() -> Box<HelperError> {
    Box::new(HelperError {
        class: "Unscripted".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: "the native port never ran".to_owned(),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
