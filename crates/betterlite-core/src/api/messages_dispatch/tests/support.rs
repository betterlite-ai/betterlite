use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};

use super::super::MessagesPublicDispatch;
use super::super::error::MessagesDispatchError;
use super::super::records::{MessagesDispatchInput, MessagesDispatchResult};
use crate::api::messages_native_call::MessagesConfigSelector;
use crate::api::messages_native_call::error::NativeMessagesFailure;
use crate::api::messages_native_call::records::{
    CallSettings, MessagesNativeCallResult, MessagesNativeRequest,
};
use crate::api::messages_native_call::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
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
    "claude-sonnet-4-5": {"litellm_provider": "anthropic", "supports_sampling_params": true}
}"#;

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the test JSON parses")
}

pub(super) fn map(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).expect("the test map parses")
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

pub(super) fn input(request: MessagesNativeRequest) -> MessagesDispatchInput {
    MessagesDispatchInput {
        request: Some(request),
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    }
}

pub(super) fn target(model: &str, provider: &str) -> ResolvedTarget {
    ResolvedTarget {
        model: model.to_owned(),
        provider: provider.to_owned(),
        api_base: None,
    }
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Config {
    pub(super) uses_provider_api_base: bool,
}

pub(super) struct Selector(pub(super) Option<Config>);

impl MessagesConfigSelector<Config> for Selector {
    fn select(&self, _provider: &str, _model: &str) -> Option<Config> {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Lookup {
    pub(super) model: Option<String>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) api_base: Option<String>,
    pub(super) api_key: Option<String>,
}

pub(super) struct Resolution {
    pub(super) target: Option<ResolvedTarget>,
    pub(super) lookups: Mutex<Vec<Lookup>>,
}

impl ProviderResolution for Resolution {
    fn resolve(&self, lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        held(&self.lookups).push(Lookup {
            model: lookup.model.map(str::to_owned),
            custom_llm_provider: lookup.custom_llm_provider.map(str::to_owned),
            api_base: lookup.api_base.map(str::to_owned),
            api_key: lookup.api_key.map(str::to_owned),
        });
        self.target.clone()
    }
}

pub(super) struct NoBridge;

impl BridgePolicy for NoBridge {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: None,
            model: request.model.to_owned(),
        })
    }
}

pub(super) struct IdentityCache;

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

pub(super) struct NoMcp;

impl McpExpansion for NoMcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        false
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

    fn sources(&self) -> CatalogSources<'_> {
        CatalogSources {
            patterns: &self.patterns,
            runtime: &self.runtime,
            packaged: &self.packaged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Recorded {
    pub(super) model: String,
    pub(super) custom_llm_provider: String,
    pub(super) api_key: Option<String>,
    pub(super) stream: bool,
    pub(super) is_async: bool,
    pub(super) kwargs: IndexMap<String, Json>,
}

pub(super) struct Port {
    answer: Json,
    calls: Mutex<Vec<Recorded>>,
}

#[async_trait]
impl NativeMessagesPort<Config> for Port {
    async fn execute(
        &self,
        call: NativeMessagesCall<Config>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        held(&self.calls).push(Recorded {
            model: call.model,
            custom_llm_provider: call.custom_llm_provider,
            api_key: call
                .api_key
                .as_ref()
                .map(ExposeSecret::expose_secret)
                .map(str::to_owned),
            stream: call.stream,
            is_async: call.is_async,
            kwargs: call.kwargs,
        });
        Ok(MessagesEntryResult::Response(self.answer.clone()))
    }
}

pub(super) struct Harness {
    pub(super) selector: Selector,
    pub(super) resolution: Resolution,
    pub(super) bridge: NoBridge,
    pub(super) cache: IdentityCache,
    pub(super) mcp: NoMcp,
    pub(super) catalogs: Catalogs,
    pub(super) port: Port,
}

impl Harness {
    pub(super) fn resolved(model: &str, provider: &str) -> Self {
        Self {
            selector: Selector(None),
            resolution: Resolution {
                target: Some(target(model, provider)),
                lookups: Mutex::new(Vec::new()),
            },
            bridge: NoBridge,
            cache: IdentityCache,
            mcp: NoMcp,
            catalogs: Catalogs::new(),
            port: Port {
                answer: json(r#"{"id":"msg_native"}"#),
                calls: Mutex::new(Vec::new()),
            },
        }
    }

    pub(super) fn refused() -> Self {
        let mut harness = Self::resolved("claude-sonnet-4-5", "anthropic");
        harness.resolution.target = None;
        harness
    }

    pub(super) fn native(mut self, model: &str, provider: &str) -> Self {
        self.resolution.target = Some(target(model, provider));
        self.selector = Selector(Some(Config::default()));
        self
    }

    pub(super) async fn dispatch(
        &self,
        input: &MessagesDispatchInput,
    ) -> Result<MessagesDispatchResult, MessagesDispatchError> {
        let sources = self.catalogs.sources();
        let seams = MessagesNativeCallSeams {
            selector: &self.selector,
            provider: &self.resolution,
            bridge: &self.bridge,
            cache: &self.cache,
            mcp: &self.mcp,
            catalogs: &sources,
        };
        MessagesPublicDispatch { native: &seams }
            .dispatch(input, &self.port)
            .await
    }

    pub(super) fn lookups(&self) -> Vec<Lookup> {
        held(&self.resolution.lookups).clone()
    }

    pub(super) fn calls(&self) -> Vec<Recorded> {
        held(&self.port.calls).clone()
    }
}

pub(super) fn native_outcome(outcome: MessagesNativeCallResult) -> Json {
    let MessagesNativeCallResult::Native(entry) = outcome else {
        panic!("the selected config runs natively")
    };
    let MessagesEntryResult::Response(answer) = *entry else {
        panic!("the port answers with a response")
    };
    answer
}

pub(super) fn secret(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}
