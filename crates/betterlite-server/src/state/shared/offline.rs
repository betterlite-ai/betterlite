use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_bedrock::credentials::chain::{AwsCredentialChain, ChainError};
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::routes::RouteMetadataError;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_guardrails::custom_code::runtime::{
    LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::sandbox::CompiledProgram;
use betterlite_guardrails::custom_code_execution::sandbox::globals::SandboxGlobals;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_registry::ports::HookPorts;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_guardrails::guardrail_dispatch::classes::{ClassStore, GuardrailClasses};
use betterlite_server_guardrails::guardrail_dispatch::decisions::DecisionsSlot;
use betterlite_server_guardrails::guardrail_dispatch::ports::{
    ClassPorts, CustomCodeHosts, McpPorts, StreamPartsError, VertexCredentials, load_stream_parts,
};
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::completion::CompletionSlot;
use betterlite_server_guardrails::guardrail_ports::error::GuardrailPortError;
use betterlite_server_guardrails::guardrail_ports::tool_policy::{
    AuthToolNames, StoreToolPolicies,
};
use betterlite_server_guardrails::guardrails::catalog_apply::ports::NoSpans;
use betterlite_server_guardrails::guardrails::custom_code_test::run::{SandboxHost, SandboxModule};
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use super::SharedGuardrails;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::server::chat_setup::vertex_embedding::credential_parts;

#[derive(Debug, thiserror::Error)]
pub enum OfflineError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Aws(#[from] ChainError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Routes(#[from] RouteMetadataError),
    #[error(transparent)]
    Tools(#[from] GuardrailPortError),
    #[error(transparent)]
    Streams(#[from] StreamPartsError),
}

struct Offline;

impl InvocationClock for Offline {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

// the offline state has no Python host, so a custom code guardrail or test call fails to load
fn offline_code() -> SandboxError<LoadFailure> {
    SandboxError::Failed(LoadFailure::Runtime(RuntimeFailure {
        message: "custom code cannot run without a started proxy's Python host".to_owned(),
    }))
}

impl ModuleHost for Offline {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Err(offline_code())
    }
}

impl SandboxHost for Offline {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn SandboxModule>, SandboxError<LoadFailure>> {
        Err(offline_code())
    }
}

// no manager and an empty map, so every guardrail secret read answers unset; split out to keep ports under the line limit
fn offline_secrets() -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    }
}

pub(super) fn ports(
    client: ProxiedClient,
    secrets: &Arc<SecretLookup>,
    logging: &ProxyLogging,
    tool_calls: &Arc<ToolCallStore>,
) -> Result<ClassPorts, OfflineError> {
    let environment = BTreeMap::<String, String>::new();
    let lookup = environment.clone();
    let config = ConfigLoader { lookup }.load("{}")?;
    let aws =
        AwsCredentialChain::from_environment(environment.clone(), &client, Arc::clone(secrets))?;
    let (clock, executor) = credential_parts(&config, &client, &aws);
    let tls = TlsPolicy::resolve(&config, &environment, None)?;
    Ok(ClassPorts {
        stream_parts: load_stream_parts(Uuid::new_v4)?,
        token: PreCallToken(Uuid::new_v4().simple().to_string()),
        catalog: BundledCatalog::default().get(),
        routes: Arc::new(RouteCatalog::parse(CATALOG)?),
        usage_cache: logging.internal_usage_cache(),
        tool_calls: Arc::new(CallerToolCallStore {
            store: Arc::clone(tool_calls),
            master_key: false,
        }),
        vertex: VertexCredentials { clock, executor },
        client,
        aws,
        tls,
        embedder: Arc::default(),
        secrets: offline_secrets(),
        clock: Arc::new(Offline),
        sink: Arc::new(NoSpans),
        environment: Arc::new(environment),
        global_keys: GlobalApiKeys::default(),
        strict_modes: config.sections.guardrail_modes.strict,
        presidio: config.sections.presidio_runtime,
        xecguard: config.sections.xecguard_runtime,
        add_function_to_prompt: config.sections.legacy_guardrails.add_function_to_prompt,
        legacy_guardrails: config.sections.legacy_guardrails,
        custom_code: CustomCodeHosts {
            module: Arc::new(Offline),
            sandbox: Arc::new(Offline),
        },
        mcp: McpPorts::default(),
        completion: CompletionSlot::new(),
        decisions: Arc::new(DecisionsSlot::new()),
    })
}

pub(crate) fn guardrails(
    client: ProxiedClient,
    logging: &ProxyLogging,
    secrets: &Arc<SecretLookup>,
    jwt_signer: &Arc<JwtSignerSlot>,
    tool_calls: &Arc<ToolCallStore>,
) -> Result<SharedGuardrails, OfflineError> {
    let built = ports(client, secrets, logging, tool_calls)?;
    let settings = HandlerSettings {
        strict_modes: built.strict_modes,
        global_skip_tool_message: false,
    };
    let hooks = HookPorts {
        client: built.client.client.clone(),
        environment: Arc::clone(&built.environment),
        secrets: built.secrets.clone(),
        router_present: false,
        slot: Arc::clone(jwt_signer),
        registered: Arc::default(),
    };
    let store = Arc::new(ClassStore::new(built));
    let names = Arc::new(AuthToolNames::new()?);
    let tools = Arc::new(StoreToolPolicies {
        registry: Arc::default(),
    });
    let factories = GuardrailFactories::new(tools, names)
        .with_hooks(hooks)
        .with_classes(Arc::<ClassStore>::clone(&store));
    let env = Box::new(BTreeMap::<String, String>::new());
    let handler = InMemoryGuardrailHandler::new(factories, env, settings);
    let publish = redis_config_change_publisher(None);
    let rows = DatabaseGuardrailRows::new(Arc::default(), Arc::default(), Arc::default(), publish);
    let runtime = Arc::new(GuardrailRuntime::new(handler, GuardrailRegistry::new(rows)));
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&runtime), store));
    add_guardrail_callbacks(logging, classes.callbacks());
    Ok(SharedGuardrails {
        runtime,
        classes,
        router_list: Arc::default(),
    })
}
