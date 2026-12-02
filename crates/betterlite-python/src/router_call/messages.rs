use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::credentials::{ANTHROPIC_VERSION, AnthropicSettings};
use betterlite_config::loader::ConfigError;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_credentials::Settings as CredentialSettings;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallInput, MessagesNativeCallResult,
};
use betterlite_core::api::messages_native_call::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    CacheControlHook, CacheControlOutcome, CacheControlRequest,
};
use betterlite_core::api::messages_options::mock::MockMessage;
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest,
};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_models::catalog::{BundledCatalog, CatalogError};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, ModelCostMapError};
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::{
    ANTHROPIC, AnthropicMessagesHost,
};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall, MessagesStreamSource,
};

use crate::completion::error::SessionError as ClientError;
use crate::completion::setup::outbound_client;

use super::services::target::set_hidden;

const CHAT_UNBUILT: &str = "the chat completions bridge for anthropic messages is not built yet";
const MCP_UNBUILT: &str = "the litellm_proxy MCP gateway expansion is not built yet";
const RESPONSES_UNBUILT: &str = "the responses API bridge for anthropic messages is not built yet";

// One router messages call could not be built: the host, its catalog or its credentials are missing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MessagesBuildError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("the anthropic credentials could not be read: {0}")]
    Credentials(#[from] ConfigError),
    #[error("the model cost map could not be read: {0}")]
    CostMap(#[from] ModelCostMapError),
    #[error("the bundled catalog could not be read: {0}")]
    Catalog(#[from] CatalogError),
    #[error("the bundled catalog is not JSON: {0}")]
    CatalogJson(serde_json::Error),
    #[error("the anthropic candidate patterns could not be read: {0}")]
    Patterns(#[from] CatalogLookupError),
    #[error("the redactor could not be built: {0}")]
    Redaction(#[from] RedactionError),
}

// The anthropic_messages leg of the router: B982's host behind B6021's MessagesCall port.
pub(crate) struct RouterMessages {
    host: AnthropicMessagesHost,
}

impl RouterMessages {
    pub(crate) fn build() -> Result<Self, MessagesBuildError> {
        let environment = process_environment();
        let client = outbound_client(&environment)?;
        let credentials = CredentialSettings::resolve_environment(&environment)?;
        let bytes = (BundledCatalog::default().asset)()?;
        let map = ModelCostMap::parse(&bytes)?;
        let source = serde_json::from_slice(&bytes).map_err(MessagesBuildError::CatalogJson)?;
        let patterns = CandidatePatterns::new()?;
        Ok(Self {
            host: AnthropicMessagesHost {
                settings: AnthropicSettings {
                    api_key: credentials.api_key,
                    auth_token: credentials.auth_token,
                    api_base: credentials.api_base,
                    use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
                    anthropic_version: ANTHROPIC_VERSION.to_owned(),
                },
                client,
                redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
                catalog: BundledCatalog::default().get(),
                map,
                source,
                patterns,
                provider_catalog: Catalog::new(),
                environment,
                known_model_names: BTreeSet::new(),
                custom_providers: BTreeSet::new(),
                credentials: GlobalCredentials::default(),
                hf: HfConfigClient {
                    client: NoHfConfig,
                    base_url: HF_CONFIG_BASE_URL.to_owned(),
                },
                budgets: Budgets::default(),
            },
        })
    }

    async fn dispatch(
        &self,
        input: &MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchError> {
        let catalogs = CatalogSources {
            patterns: &self.host.patterns,
            runtime: &self.host.source,
            packaged: &self.host.source,
        };
        let seams = MessagesNativeCallSeams {
            selector: self,
            provider: &self.host,
            bridge: self,
            cache: self,
            mcp: self,
            catalogs: &catalogs,
        };
        MessagesPublicDispatch { native: &seams }
            .dispatch(input, self)
            .await
            .map(|dispatched| dispatched.outcome)
    }

    // FailureContext.dispatch maps the dispatch error; litellm's exception table maps it to a class.
    fn failure(&self, input: &MessagesDispatchInput, error: &MessagesDispatchError) -> ErrorClass {
        let context = FailureContext {
            model: input
                .request
                .as_ref()
                .map_or("", |request| request.model.as_str()),
            provider: Some(ANTHROPIC),
            redactor: &self.host.redactor,
        };
        let failure = context.dispatch(error);
        failure_class(&failure, &self.host.redactor)
    }
}

#[async_trait]
impl MessagesCall for RouterMessages {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        let model = Some(input.request.model.clone());
        let hidden = hidden_params_of(&input.forwarded, input.request.api_base.as_deref());
        let dispatch_input = MessagesDispatchInput {
            request: Some(input.request),
            settings: input.settings,
            forwarded: input.forwarded,
        };
        let outcome = self
            .dispatch(&dispatch_input)
            .await
            .map_err(|error| self.failure(&dispatch_input, &error))?;
        let answer = entry_of(outcome).map(|entry| with_hidden(entry, &hidden))?;
        Ok(MessagesCallAnswer {
            answer,
            source: Arc::new(RouterSource { hidden, model }),
        })
    }
}

// The live facts FallbackAwareAnthropicMessagesStream reads off its source iterator.
struct RouterSource {
    hidden: HiddenParams,
    model: Option<String>,
}

impl MessagesStreamSource for RouterSource {
    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }
}

// anthropic_messages_handler: B1134's dispatcher answer, or the exception class it maps to.
fn failure_class(failure: &MessagesFailure, redactor: &Redactor) -> ErrorClass {
    let raw = RawException {
        model: failure.model.clone().unwrap_or_default(),
        custom_llm_provider: failure.provider.clone().unwrap_or_default(),
        error_str: failure.message.clone(),
        status_code: failure.status,
        status_code_is_synthesized: failure.status.is_none(),
        message: Some(failure.message.clone()),
        body: None,
        exception_type: failure.class.clone(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}

// The deployment's hidden params, stamped into the args by the clients step; the typed request
// carries api_base once the messages input has split it out of the forwarded arguments.
fn hidden_params_of(forwarded: &RequestMap, typed_base: Option<&str>) -> HiddenParams {
    let model_info = object_at(forwarded, "model_info").or_else(|| {
        object_at(forwarded, "litellm_metadata").and_then(|metadata| metadata.get("model_info"))
    });
    let id = model_info
        .and_then(|fields| fields.get("id"))
        .cloned()
        .unwrap_or(Json::Null);
    let api_base = forwarded
        .get("api_base")
        .cloned()
        .or_else(|| typed_base.map(|base| Json::Text(base.to_owned())))
        .unwrap_or(Json::Null);
    let mut hidden = HiddenParams::new();
    hidden.insert(String::from("model_id"), id);
    hidden.insert(String::from("api_base"), api_base);
    hidden.insert(
        String::from("additional_headers"),
        Json::Object(JsonObject::new()),
    );
    hidden
}

fn object_at<'map>(map: &'map RequestMap, key: &str) -> Option<&'map JsonObject> {
    match map.get(key) {
        Some(Json::Object(fields)) => Some(fields),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
    }
}

// B1134's answer as the entry result the router carries: the mock body, the native entry, or the
// class an unbuilt bridge names (answer_of in the messages family does the same for its own caller).
fn entry_of(result: MessagesNativeCallResult) -> Result<MessagesEntryResult, ErrorClass> {
    match result {
        MessagesNativeCallResult::Mock(message) => {
            Ok(MessagesEntryResult::Response(mock_json(&message)?))
        }
        MessagesNativeCallResult::Native(entry) => Ok(*entry),
        MessagesNativeCallResult::Mcp(_) => Err(plain_error(MCP_UNBUILT)),
        MessagesNativeCallResult::Responses(_) => Err(plain_error(RESPONSES_UNBUILT)),
        MessagesNativeCallResult::Chat(_) => Err(plain_error(CHAT_UNBUILT)),
    }
}

fn mock_json(message: &MockMessage) -> Result<Json, ErrorClass> {
    let encoded =
        serde_json::to_string(message).map_err(|error| plain_error(&error.to_string()))?;
    serde_json::from_str(&encoded).map_err(|error| plain_error(&error.to_string()))
}

fn with_hidden(outcome: MessagesEntryResult, hidden: &HiddenParams) -> MessagesEntryResult {
    match outcome {
        MessagesEntryResult::Response(mut body) => {
            set_hidden(&mut body, hidden);
            MessagesEntryResult::Response(body)
        }
        other @ (MessagesEntryResult::Stream(_) | MessagesEntryResult::None) => other,
    }
}

// B312's streaming entry is not built; the plain helper's answer comes back unchanged.
pub(crate) struct RouterEntry;

#[async_trait]
impl MessagesEntry for RouterEntry {
    async fn with_streaming_fallbacks(
        &self,
        call: MessagesEntryCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        call.router
            .generic_call_with_fallbacks(call.call_type, call.executor, None, call.request)
            .await
    }
}

// B4126 owns the cache-control injection; until it lands this hook hands the request back unchanged.
impl CacheControlHook for RouterMessages {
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

// No deployment opts into the Responses bridge in a Python session, so its policy answers no mode.
impl BridgePolicy for RouterMessages {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: None,
            model: request.model.to_owned(),
        })
    }
}

// The litellm_proxy MCP gateway expands nothing.
impl McpExpansion for RouterMessages {
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}

impl MessagesConfigSelector<()> for RouterMessages {
    fn select(&self, provider: &str, _model: &str) -> Option<()> {
        (provider == ANTHROPIC).then_some(())
    }
}

// The provider half of anthropic_messages_handler: B10247's Anthropic host sends for this router.
#[async_trait]
impl NativeMessagesPort<()> for RouterMessages {
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        self.host
            .send(call)
            .await
            .map_err(MessagesFailure::into_native)
    }
}
