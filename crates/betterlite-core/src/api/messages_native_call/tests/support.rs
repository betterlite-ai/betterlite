use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::AnthropicMessagesHandler;
use super::super::MessagesConfigSelector;
use super::super::error::{MessagesNativeCallError, NativeMessagesFailure};
use super::super::records::{
    CallSettings, MessagesNativeCallInput, MessagesNativeCallResult, MessagesNativeRequest,
};
use super::super::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
    NativeMessagesTarget,
};
use crate::api::messages_native_execute::entry::MessagesEntryResult;
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use crate::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ProviderLookup, ProviderResolution, ResolvedTarget,
};
use crate::responses_bridge::ModelInfoError;

const MODELS: &str = r#"{
    "claude-sonnet-4-5": {"litellm_provider": "anthropic", "supports_sampling_params": true},
    "gemini/gemini-2.5-pro": {"litellm_provider": "gemini", "supports_sampling_params": true}
}"#;

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the test JSON parses")
}

pub(super) fn map(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).expect("the test map parses")
}

pub(super) fn target(model: &str, provider: &str, api_base: Option<&str>) -> ResolvedTarget {
    ResolvedTarget {
        model: model.to_owned(),
        provider: provider.to_owned(),
        api_base: api_base.map(str::to_owned),
    }
}

// A poisoned lock still answers, and a seam that returns Result cannot use expect
pub(super) fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn request(model: &str) -> MessagesNativeRequest {
    MessagesNativeRequest {
        model: model.to_owned(),
        messages: vec![json(r#"{"role":"user","content":"hi"}"#)],
        max_tokens: Some(32),
        metadata: None,
        stop_sequences: None,
        stream: false,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        tools: None,
        top_k: None,
        top_p: None,
        container: None,
        api_base: None,
        custom_llm_provider: None,
        presanitized: true,
        api_key: None,
        client: None,
    }
}

pub(super) fn call_input(request: MessagesNativeRequest) -> MessagesNativeCallInput {
    MessagesNativeCallInput {
        request,
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    }
}

pub(super) struct Catalogs {
    patterns: CandidatePatterns,
    runtime: RawCatalog,
    packaged: RawCatalog,
}

impl Catalogs {
    fn new() -> Self {
        Self {
            patterns: CandidatePatterns::new().expect("candidate patterns"),
            runtime: serde_json::from_str(MODELS).expect("runtime catalog"),
            packaged: serde_json::from_str("{}").expect("packaged catalog"),
        }
    }

    pub(super) fn sources(&self) -> CatalogSources<'_> {
        CatalogSources {
            patterns: &self.patterns,
            runtime: &self.runtime,
            packaged: &self.packaged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FakeConfig {
    pub(super) uses_provider_api_base: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lookup {
    pub(super) model: Option<String>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) api_base: Option<String>,
    pub(super) api_key_present: bool,
}

pub(super) struct Resolution {
    pub(super) target: Option<ResolvedTarget>,
    pub(super) lookups: Mutex<Vec<Lookup>>,
}

impl ProviderResolution for Resolution {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        self.lookups.lock().expect("the lookup lock").push(Lookup {
            model: lookup.model.map(str::to_owned),
            custom_llm_provider: lookup.custom_llm_provider.map(str::to_owned),
            api_base: lookup.api_base.map(str::to_owned),
            api_key_present: lookup.api_key.is_some(),
        });
        self.target.clone()
    }
}

pub(super) struct Selector {
    pub(super) config: Option<FakeConfig>,
    pub(super) asked: Mutex<Vec<(String, String)>>,
}

impl MessagesConfigSelector<FakeConfig> for Selector {
    fn select(&self, provider: &str, model: &str) -> Option<FakeConfig> {
        self.asked
            .lock()
            .expect("the selector lock")
            .push((provider.to_owned(), model.to_owned()));
        self.config
    }
}

pub(super) struct Bridges {
    pub(super) modes: BTreeMap<String, String>,
    pub(super) fail_for: Option<String>,
    pub(super) asked: Mutex<Vec<(String, String)>>,
}

impl BridgePolicy for Bridges {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        let mut asked = held(&self.asked);
        asked.push((
            request.model.to_owned(),
            request.custom_llm_provider.to_owned(),
        ));
        if self.fail_for.as_deref() == Some(request.model) {
            return Err(ModelInfoError::Unknown {
                model: request.model.to_owned(),
            });
        }
        Ok(BridgeOutcome {
            mode: self.modes.get(request.model).cloned(),
            model: request.model.to_owned(),
        })
    }
}

pub(super) struct CacheReplacement {
    pub(super) messages: Option<Vec<Json>>,
    pub(super) system: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HookRequest {
    pub(super) model: String,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) tools: Option<Vec<Json>>,
    pub(super) api_base: Option<String>,
    pub(super) kwargs: IndexMap<String, Json>,
}

pub(super) struct Hook {
    pub(super) replacement: Option<CacheReplacement>,
    pub(super) requests: Mutex<Vec<HookRequest>>,
}

impl CacheControlHook for Hook {
    fn maybe_inject_cache_control(
        &self,
        request: CacheControlRequest<'_>,
    ) -> Result<CacheControlOutcome, MessagesExecuteError> {
        let mut requests = held(&self.requests);
        requests.push(HookRequest {
            model: request.model.to_owned(),
            custom_llm_provider: request.custom_llm_provider.map(str::to_owned),
            tools: request.tools.map(<[Json]>::to_vec),
            api_base: request.api_base.map(str::to_owned),
            kwargs: request.kwargs.clone(),
        });
        let messages = match &self.replacement {
            Some(replacement) => replacement
                .messages
                .clone()
                .unwrap_or_else(|| request.messages.to_vec()),
            None => request.messages.to_vec(),
        };
        let system = match &self.replacement {
            Some(replacement) => replacement.system.clone(),
            None => request.system.cloned(),
        };
        Ok(CacheControlOutcome { messages, system })
    }
}

pub(super) struct Mcp {
    pub(super) expands: bool,
}

impl McpExpansion for Mcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        self.expands
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallFlags {
    pub(super) stream: bool,
    pub(super) is_async: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Credentials {
    pub(super) api_key: bool,
    pub(super) client: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Provider { uses_provider_api_base: bool },
    OpenAiLike { cache_control_ttl: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Recorded {
    pub(super) target: Target,
    pub(super) model: String,
    pub(super) messages: Vec<Json>,
    pub(super) optional: IndexMap<String, Json>,
    pub(super) api_base: Option<String>,
    pub(super) provider_api_base: Option<String>,
    pub(super) resolved_api_base: Option<String>,
    pub(super) custom_llm_provider: String,
    pub(super) flags: CallFlags,
    pub(super) credentials: Credentials,
    pub(super) kwargs: IndexMap<String, Json>,
}

pub(super) struct Port {
    pub(super) answer: Json,
    pub(super) failure: Option<NativeMessagesFailure>,
    pub(super) calls: Mutex<Vec<Recorded>>,
}

#[async_trait]
impl NativeMessagesPort<FakeConfig> for Port {
    async fn execute(
        &self,
        call: NativeMessagesCall<FakeConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let (target, uses_provider_api_base) = match &call.target {
            NativeMessagesTarget::Provider(config) => (
                Target::Provider {
                    uses_provider_api_base: config.uses_provider_api_base,
                },
                config.uses_provider_api_base,
            ),
            NativeMessagesTarget::OpenAiLike { cache_control_ttl } => (
                Target::OpenAiLike {
                    cache_control_ttl: *cache_control_ttl,
                },
                false,
            ),
        };
        self.calls.lock().expect("the port lock").push(Recorded {
            target,
            model: call.model.clone(),
            messages: call.messages.clone(),
            optional: call.optional_request_params.clone(),
            api_base: call.api_base.clone(),
            provider_api_base: call.provider_api_base.clone(),
            resolved_api_base: call
                .resolved_api_base(uses_provider_api_base)
                .map(str::to_owned),
            custom_llm_provider: call.custom_llm_provider.clone(),
            flags: CallFlags {
                stream: call.stream,
                is_async: call.is_async,
            },
            credentials: Credentials {
                api_key: call.api_key.is_some(),
                client: call.client.is_some(),
            },
            kwargs: call.kwargs,
        });
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(MessagesEntryResult::Response(self.answer.clone()))
    }
}

pub(super) struct Harness {
    pub(super) selector: Selector,
    pub(super) resolution: Resolution,
    pub(super) bridges: Bridges,
    pub(super) hook: Hook,
    pub(super) mcp: Mcp,
    pub(super) catalogs: Catalogs,
    pub(super) port: Port,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            selector: Selector {
                config: None,
                asked: Mutex::new(Vec::new()),
            },
            resolution: Resolution {
                target: None,
                lookups: Mutex::new(Vec::new()),
            },
            bridges: Bridges {
                modes: BTreeMap::new(),
                fail_for: None,
                asked: Mutex::new(Vec::new()),
            },
            hook: Hook {
                replacement: None,
                requests: Mutex::new(Vec::new()),
            },
            mcp: Mcp { expands: false },
            catalogs: Catalogs::new(),
            port: Port {
                answer: json(r#"{"id":"msg_native"}"#),
                failure: None,
                calls: Mutex::new(Vec::new()),
            },
        }
    }
}

impl Harness {
    pub(super) fn resolved(model: &str, provider: &str) -> Self {
        Self::resolved_with_base(model, provider, None)
    }

    pub(super) fn resolved_with_base(model: &str, provider: &str, api_base: Option<&str>) -> Self {
        let mut harness = Self::default();
        harness.resolution.target = Some(target(model, provider, api_base));
        harness
    }

    pub(super) fn native(model: &str, provider: &str) -> Self {
        let mut harness = Self::resolved(model, provider);
        harness.selector.config = Some(FakeConfig {
            uses_provider_api_base: false,
        });
        harness
    }

    pub(super) async fn run(
        &self,
        input: &MessagesNativeCallInput,
    ) -> Result<MessagesNativeCallResult, MessagesNativeCallError> {
        let sources = self.catalogs.sources();
        let seams = MessagesNativeCallSeams {
            selector: &self.selector,
            provider: &self.resolution,
            bridge: &self.bridges,
            cache: &self.hook,
            mcp: &self.mcp,
            catalogs: &sources,
        };
        AnthropicMessagesHandler { seams: &seams }
            .anthropic_messages(input, &self.port)
            .await
    }

    pub(super) fn recorded(&self) -> Recorded {
        self.port
            .calls
            .lock()
            .expect("the port lock")
            .pop()
            .expect("the port ran")
    }
}

pub(super) fn chat(
    outcome: MessagesNativeCallResult,
) -> super::super::records::MessagesForwardCall {
    let MessagesNativeCallResult::Chat(call) = outcome else {
        panic!("the call routes to chat")
    };
    *call
}
