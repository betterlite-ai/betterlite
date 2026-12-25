pub mod error;
pub(super) mod mcp_ports;
mod tests;

use std::sync::Arc;
use std::time::SystemTime;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_guardrails::custom_code_execution::python_host::PythonModuleHost;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup as GuardrailSecrets;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_guardrails::primitives::call::Primitives;
use betterlite_guardrails::primitives::http::user_url_transport::UserUrlTransport;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::bedrock_dispatch::runtime::user_urls;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::session_hooks::fields::CallerToolCallStore;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::server::chat_setup::vertex_embedding::credential_parts;
use betterlite_server_guardrails::guardrail_dispatch::ports::{
    CallerToolCalls, ClassPortInputs, CustomCodeHosts, StreamParts, StreamPartsError,
    VertexCredentials, load_stream_parts,
};
use betterlite_server_guardrails::guardrails::catalog_apply::ports::NoSpans;
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::interpreter::HooksInterpreter;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use self::error::ClassPortsError;
use self::mcp_ports::{McpSlot, mcp_ports};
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
    pub(super) tool_calls: &'boot Arc<ToolCallStore>,
    pub(super) python_hooks: &'boot Arc<PythonHooks>,
    pub(super) mcp: &'boot McpSlot,
}

// boot_guardrails attaches the stream services when it creates the class store.
pub(super) fn build_classes(inputs: ClassInputs<'_>) -> Result<ClassPortInputs, ClassPortsError> {
    let sections = &inputs.config.sections;
    let chat = inputs.chat;
    let (clock, executor) = credential_parts(inputs.config, &chat.client, inputs.aws);
    let services = shared_services(inputs);
    let custom_code = custom_code_host(inputs)?;
    Ok(ClassPortInputs {
        client: chat.client.clone(),
        tls: TlsPolicy::resolve(inputs.config, inputs.environment, None)?,
        token: PreCallToken(Uuid::new_v4().simple().to_string()),
        secrets: services.secrets,
        embedder: Arc::default(),
        tool_calls: services.tool_calls,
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
        custom_code,
        mcp: mcp_ports(inputs.mcp, inputs.config),
    })
}

fn custom_code_host(inputs: ClassInputs<'_>) -> Result<CustomCodeHosts, ClassPortsError> {
    let transport = UserUrlTransport {
        fetcher: user_urls(inputs.config),
        client: inputs.chat.client.clone(),
    };
    let interpreter = HooksInterpreter {
        hooks: Arc::clone(inputs.python_hooks),
        runtime: Handle::current(),
    };
    // one host per process, so the held guardrails and the test route share its interpreter and compile cache
    let primitives = Primitives::new(transport)?;
    let host = Arc::new(PythonModuleHost::new(interpreter, Arc::new(primitives)));
    Ok(CustomCodeHosts {
        module: Arc::<PythonModuleHost<UserUrlTransport>>::clone(&host),
        sandbox: host,
    })
}

struct SharedServices {
    secrets: Arc<StartedSecrets>,
    environment: Arc<Env>,
    tool_calls: Arc<dyn CallerToolCalls>,
}

fn shared_services(inputs: ClassInputs<'_>) -> SharedServices {
    let tool_calls = CallerToolCallStore {
        store: Arc::clone(inputs.tool_calls),
        master_key: inputs.config.general_settings.master_key.is_some(),
    };
    SharedServices {
        secrets: Arc::new(StartedSecrets {
            lookup: Arc::clone(inputs.secrets),
            environment: Arc::clone(inputs.live_environment),
        }),
        environment: Arc::new(inputs.environment.clone()),
        tool_calls: Arc::new(tool_calls),
    }
}

// Startup builds the shared services once; a missing tokenizer or redactor stops startup with the error returned.
pub fn stream_parts() -> Result<Arc<StreamParts>, StreamPartsError> {
    load_stream_parts(Uuid::new_v4).inspect_err(|error| {
        tracing::error!(%error, "guardrail stream services could not be built");
    })
}
