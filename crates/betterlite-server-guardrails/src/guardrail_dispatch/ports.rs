use std::sync::Arc;

use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::invoke_events::ids::IdFunction;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{legacy_guardrails, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::TlsPolicy;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::custom_code::runtime::ModuleHost;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use uuid::Uuid;

use super::callback::LiveCallback;
use super::decisions::DecisionsSlot;
use super::live::LiveGuardrail;
use super::router_kinds::completion::CompletionSlot;
use super::semantic::EmbedderSlot;
use crate::guardrails::custom_code_test::run::SandboxHost;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

pub trait CallerToolCalls: Send + Sync {
    fn for_key(&self, auth: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache>;
}

pub struct ClassPortInputs {
    pub client: ProxiedClient,
    pub tls: TlsPolicy,
    pub token: PreCallToken,
    pub secrets: Arc<dyn SecretLookup + Send + Sync>,
    pub embedder: Arc<EmbedderSlot>,
    pub tool_calls: Arc<dyn CallerToolCalls>,
    pub presidio: presidio_runtime::Settings,
    pub xecguard: xecguard_runtime::Settings,
    pub clock: Arc<dyn InvocationClock>,
    pub sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    pub environment: Arc<dyn EnvironmentLookup>,
    // litellm_settings.api_key and openai_key, the globals OpenAI moderation falls back to
    pub global_keys: GlobalApiKeys,
    // LITELLM_STRICT_GUARDRAIL_MODES, which the vendor constructors hand to GuardrailBase
    pub strict_modes: bool,
    pub aws: AwsCredentialChain,
    pub vertex: VertexCredentials,
    // the proxy's internal usage cache, where Bedrock's incremental scan remembers scanned segments
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub catalog: Arc<ModelCatalog>,
    pub routes: Arc<RouteCatalog>,
    pub legacy_guardrails: legacy_guardrails::Settings,
    pub add_function_to_prompt: bool,
    pub custom_code: CustomCodeHosts,
}

pub struct ClassPorts {
    pub stream_parts: Arc<StreamParts>,
    pub client: ProxiedClient,
    pub tls: TlsPolicy,
    pub token: PreCallToken,
    pub secrets: Arc<dyn SecretLookup + Send + Sync>,
    pub embedder: Arc<EmbedderSlot>,
    pub tool_calls: Arc<dyn CallerToolCalls>,
    pub presidio: presidio_runtime::Settings,
    pub xecguard: xecguard_runtime::Settings,
    pub clock: Arc<dyn InvocationClock>,
    pub sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    pub environment: Arc<dyn EnvironmentLookup>,
    // litellm_settings.api_key and openai_key, the globals OpenAI moderation falls back to
    pub global_keys: GlobalApiKeys,
    // LITELLM_STRICT_GUARDRAIL_MODES, which the vendor constructors hand to GuardrailBase
    pub strict_modes: bool,
    pub aws: AwsCredentialChain,
    pub vertex: VertexCredentials,
    // the proxy's internal usage cache, where Bedrock's incremental scan remembers scanned segments
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub catalog: Arc<ModelCatalog>,
    pub routes: Arc<RouteCatalog>,
    pub legacy_guardrails: legacy_guardrails::Settings,
    pub add_function_to_prompt: bool,
    pub custom_code: CustomCodeHosts,
    // the proxy router the judge and the content filter call; B8790 fills it at server start
    pub completion: CompletionSlot,
    // the proxy router and SDK client the decision model guardrail calls; B10603 fills it at server start
    pub decisions: Arc<DecisionsSlot>,
}

impl ClassPorts {
    // a held class and a legacy callback built over these ports share the process's pre-call token, stream parts and clock
    #[must_use]
    pub fn live_callback(
        &self,
        live: LiveGuardrail,
        base: GuardrailBase,
        scoping: CallbackScoping,
    ) -> LiveCallback {
        LiveCallback {
            live: Arc::new(live),
            base: Arc::new(base),
            token: self.token.clone(),
            scoping,
            stream_parts: Arc::clone(&self.stream_parts),
            clock: Arc::clone(&self.clock),
        }
    }
}

impl ClassPortInputs {
    #[must_use]
    pub fn with_stream_parts(self, stream_parts: Arc<StreamParts>) -> ClassPorts {
        ClassPorts {
            stream_parts,
            client: self.client,
            tls: self.tls,
            token: self.token,
            secrets: self.secrets,
            embedder: self.embedder,
            tool_calls: self.tool_calls,
            presidio: self.presidio,
            xecguard: self.xecguard,
            clock: self.clock,
            sink: self.sink,
            environment: self.environment,
            global_keys: self.global_keys,
            strict_modes: self.strict_modes,
            aws: self.aws,
            vertex: self.vertex,
            usage_cache: self.usage_cache,
            catalog: self.catalog,
            routes: self.routes,
            legacy_guardrails: self.legacy_guardrails,
            add_function_to_prompt: self.add_function_to_prompt,
            custom_code: self.custom_code,
            completion: CompletionSlot::new(),
            decisions: Arc::new(DecisionsSlot::new()),
        }
    }
}

// One Python host behind both, so held custom code guardrails and the test route share its interpreter and compiled policy
pub struct CustomCodeHosts {
    pub module: Arc<dyn ModuleHost>,
    pub sandbox: Arc<dyn SandboxHost>,
}

pub struct VertexCredentials {
    pub clock: Arc<dyn CredentialClock>,
    pub executor: Arc<dyn CredentialExecutor>,
}

pub struct StreamParts {
    pub counter: CollectedCounter,
    pub redactor: Arc<Redactor>,
    pub ids: Arc<dyn IdSource>,
}

#[derive(Debug, thiserror::Error)]
pub enum StreamPartsError {
    #[error("the bundled tokenizer is not available for guardrail stream assembly")]
    MissingTokenizer,
    #[error("the guardrail stream redactor could not be built: {source}")]
    Redactor {
        #[source]
        source: RedactionError,
    },
}

// Built once per class store: the bundled counter loads once, and ids follow LiteLLM's uuid4 default.
pub fn load_stream_parts(next: fn() -> Uuid) -> Result<Arc<StreamParts>, StreamPartsError> {
    let counter = CollectedCounter::bundled().ok_or(StreamPartsError::MissingTokenizer)?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|source| StreamPartsError::Redactor { source })?;
    Ok(Arc::new(StreamParts {
        counter,
        redactor: Arc::new(redactor),
        ids: Arc::new(IdFunction { next }),
    }))
}
