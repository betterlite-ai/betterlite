pub mod error;
mod tests;

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup as GuardrailSecrets;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::routing::routing_value_store::wall_clock;
use betterlite_server::server::chat_setup::vertex_embedding::credential_parts;
use betterlite_server_guardrails::guardrail_dispatch::ports::{
    ClassPortInputs, StreamParts, StreamPartsError, VertexCredentials, load_stream_parts,
};
use betterlite_server_guardrails::guardrails::catalog_apply::ports::NoSpans;
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use self::error::ClassPortsError;
use super::ports::Env;
use crate::job_scheduler::SystemClock;

struct StartedSecrets {
    lookup: Arc<SecretLookup>,
    environment: Arc<AsyncMutex<Env>>,
}

impl GuardrailSecrets for StartedSecrets {
    fn get_secret_str(&self, name: &str) -> Option<SecretString> {
        // Initializers are synchronous and can run on a Tokio worker during a reload.
        let Ok(environment) = self.environment.try_lock() else {
            tracing::warn!("guardrail secret lookup could not read the busy environment");
            return None;
        };
        let result = self.lookup.get_secret_str(&environment, name, None);
        drop(environment);
        result.unwrap_or_else(|_error| {
            tracing::warn!("guardrail secret lookup failed");
            None
        })
    }
}

impl InvocationClock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ClassInputs<'boot> {
    pub(super) config: &'boot Config,
    pub(super) environment: &'boot Env,
    pub(super) chat: &'boot ChatExecutor,
    pub(super) aws: &'boot AwsCredentialChain,
    pub(super) logging: &'boot ProxyLogging,
    pub(super) secrets: &'boot Arc<SecretLookup>,
    pub(super) live_environment: &'boot Arc<AsyncMutex<Env>>,
    pub(super) worker_prompt: bool,
}

// boot_guardrails attaches the stream services when it creates the class store.
pub(super) fn build_classes(inputs: ClassInputs<'_>) -> Result<ClassPortInputs, ClassPortsError> {
    let sections = &inputs.config.sections;
    let chat = inputs.chat;
    let (clock, executor) = credential_parts(inputs.config, &chat.client, inputs.aws);
    let services = shared_services(inputs)?;
    Ok(ClassPortInputs {
        client: chat.client.clone(),
        tls: TlsPolicy::resolve(inputs.config, inputs.environment, None)?,
        token: PreCallToken(Uuid::new_v4().simple().to_string()),
        secrets: services.secrets,
        embedder: Arc::default(),
        tool_cache: services.tool_cache,
        presidio: sections.presidio_runtime,
        xecguard: sections.xecguard_runtime.clone(),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NoSpans),
        environment: services.environment,
        global_keys: GlobalApiKeys {
            api_key: sections.resource_sdk_settings.api_key.clone(),
            openai_key: sections.resource_sdk_settings.openai_key.clone(),
        },
        strict_modes: sections.guardrail_modes.strict,
        aws: inputs.aws.clone(),
        vertex: VertexCredentials { clock, executor },
        usage_cache: inputs.logging.internal_usage_cache(),
        catalog: Arc::clone(&chat.bundled_catalog),
        routes: Arc::new(RouteCatalog::parse(CATALOG)?),
        legacy_guardrails: sections.legacy_guardrails.clone(),
        add_function_to_prompt: inputs.worker_prompt
            || sections.legacy_guardrails.add_function_to_prompt,
    })
}

struct SharedServices {
    secrets: Arc<StartedSecrets>,
    environment: Arc<Env>,
    tool_cache: Arc<DualLocalCache>,
}

fn shared_services(inputs: ClassInputs<'_>) -> Result<SharedServices, ClassPortsError> {
    let diagnostics = Diagnostics {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?),
        emit: Arc::new(|event| tracing::debug!("{}", event.message)),
    };
    let cache = DualLocalCache::new(
        None,
        None,
        &inputs.config.sections.local_ttl_cache,
        wall_clock(),
        diagnostics,
    );
    Ok(SharedServices {
        secrets: Arc::new(StartedSecrets {
            lookup: Arc::clone(inputs.secrets),
            environment: Arc::clone(inputs.live_environment),
        }),
        environment: Arc::new(inputs.environment.clone()),
        tool_cache: Arc::new(cache),
    })
}

// Startup builds the shared services once; a missing tokenizer or redactor stops startup with the error returned.
pub fn stream_parts() -> Result<Arc<StreamParts>, StreamPartsError> {
    load_stream_parts(Uuid::new_v4).inspect_err(|error| {
        tracing::error!(%error, "guardrail stream services could not be built");
    })
}
