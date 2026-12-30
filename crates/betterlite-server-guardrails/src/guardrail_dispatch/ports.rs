use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_auth::auth_end_users::object::EndUserObjectError;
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
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_guardrails::custom_code::runtime::ModuleHost;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::mcp_end_user_permission::ports::{
    AccessGroupServers, EndUserPermissions,
};
use betterlite_guardrails::mcp_security::ports::RegisteredServers;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::source::CatalogStore;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use uuid::Uuid;

use super::decisions::DecisionsSlot;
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
    pub secrets: LiveSecrets,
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
    // the one live cost map; a scan loads it once and lends that catalog to every lookup in the scan
    pub model_cost: Arc<CatalogStore>,
    pub routes: Arc<RouteCatalog>,
    pub legacy_guardrails: legacy_guardrails::Settings,
    pub add_function_to_prompt: bool,
    pub custom_code: CustomCodeHosts,
    pub mcp: McpPorts,
}

pub struct ClassPorts {
    pub stream_parts: Arc<StreamParts>,
    pub client: ProxiedClient,
    pub tls: TlsPolicy,
    pub token: PreCallToken,
    pub secrets: LiveSecrets,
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
    // the one live cost map; a scan loads it once and lends that catalog to every lookup in the scan
    pub model_cost: Arc<CatalogStore>,
    pub routes: Arc<RouteCatalog>,
    pub legacy_guardrails: legacy_guardrails::Settings,
    pub add_function_to_prompt: bool,
    pub custom_code: CustomCodeHosts,
    pub mcp: McpPorts,
    // the proxy router the judge and the content filter call; B8790 fills it at server start
    pub completion: CompletionSlot,
    // the proxy router and SDK client the decision model guardrail calls; B10603 fills it at server start
    pub decisions: Arc<DecisionsSlot>,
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
            model_cost: self.model_cost,
            routes: self.routes,
            legacy_guardrails: self.legacy_guardrails,
            add_function_to_prompt: self.add_function_to_prompt,
            custom_code: self.custom_code,
            mcp: self.mcp,
            completion: CompletionSlot::new(),
            decisions: Arc::new(DecisionsSlot::new()),
        }
    }
}

// B3815's MCP classes read the cached end-user lookup, the access group expansion and the registered server ids
pub struct McpPorts {
    pub end_users: Arc<dyn EndUserPermissions>,
    pub access_groups: Arc<dyn AccessGroupServers>,
    pub servers: Arc<dyn RegisteredServers>,
}

// a state without an MCP registry or a database: no end-user row, no access group server and no registered server
struct NoMcp;

#[async_trait]
impl EndUserPermissions for NoMcp {
    async fn end_user(
        &self,
        _end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        Err(EndUserObjectError::NoDatabase)
    }
}

#[async_trait]
impl AccessGroupServers for NoMcp {
    async fn servers(&self, _access_groups: &[String]) -> Vec<String> {
        Vec::new()
    }
}

#[async_trait]
impl RegisteredServers for NoMcp {
    async fn server_ids(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }
}

impl Default for McpPorts {
    fn default() -> Self {
        Self {
            end_users: Arc::new(NoMcp),
            access_groups: Arc::new(NoMcp),
            servers: Arc::new(NoMcp),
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
