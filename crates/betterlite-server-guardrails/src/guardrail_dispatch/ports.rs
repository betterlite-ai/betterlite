use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{legacy_guardrails, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::TlsPolicy;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::executor::CredentialExecutor;

use super::semantic::EmbedderSlot;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

pub struct ClassPorts {
    pub client: ProxiedClient,
    pub tls: TlsPolicy,
    pub token: PreCallToken,
    pub secrets: Arc<dyn SecretLookup + Send + Sync>,
    pub embedder: Arc<EmbedderSlot>,
    pub tool_cache: Arc<DualLocalCache>,
    pub presidio: presidio_runtime::Settings,
    pub xecguard: xecguard_runtime::Settings,
    pub clock: Arc<dyn InvocationClock>,
    pub sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    pub environment: Arc<dyn EnvironmentLookup>,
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
}

pub struct VertexCredentials {
    pub clock: Arc<dyn CredentialClock>,
    pub executor: Arc<dyn CredentialExecutor>,
}
