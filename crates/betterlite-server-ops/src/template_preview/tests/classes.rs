use std::{collections::BTreeMap, sync::Arc, time::SystemTime};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::{
    backend::memory::local::LocalMemoryOps,
    dual_cache::{DualCache, DualCacheSettings},
};
use betterlite_config::{
    proxy::ProxyPolicy,
    sections::{
        legacy_guardrails, presidio_runtime,
        vertex_credential_sources::credential_source::ConfiguredCredentials, xecguard_runtime,
    },
    tls::{TlsPolicy, Verification},
    types::ProxyTrust,
};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_results::caller_store::{ToolCallCaller, ToolCallStore};
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::{
    custom_code::runtime::{LoadFailure, LoadedModule, ModuleHost},
    custom_code_execution::{
        execution::error::SandboxError,
        sandbox::{CompiledProgram, globals::SandboxGlobals},
    },
    guardrail_deployment::markers::PreCallToken,
    guardrail_registry::{
        build::GuardrailFactories,
        handler::{HandlerSettings, InMemoryGuardrailHandler},
        postgres_rows::DatabaseGuardrailRows,
        registry::GuardrailRegistry,
    },
    guardrail_startup::runtime::GuardrailRuntime,
    openai_moderation::GlobalApiKeys,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server_guardrails::{
    guardrail_dispatch::{
        classes::{ClassStore, GuardrailClasses},
        decisions::DecisionsSlot,
        ports::{
            CallerToolCalls, ClassPorts, CustomCodeHosts, McpPorts, VertexCredentials,
            load_stream_parts,
        },
        router_kinds::completion::CompletionSlot,
    },
    guardrail_ports::tool_policy::{AuthToolNames, StoreToolPolicies},
    guardrails::{
        catalog_apply::ports::NoSpans,
        custom_code_test::run::{SandboxHost, SandboxModule},
        unified_guardrail::apply_record::InvocationClock,
    },
};
use betterlite_vertex::{
    credential_sources::sdk::CredentialClock,
    token_cache::{
        error::CredentialCacheError,
        executor::{CredentialExecutor, LoadedCredential},
        record::CredentialSnapshot,
    },
};
use futures_util::future::BoxFuture;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

struct Offline;

impl InvocationClock for Offline {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}
impl CredentialClock for Offline {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}
impl CredentialExecutor for Offline {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> BoxFuture<'borrow, Result<LoadedCredential, CredentialCacheError>> {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }
    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> BoxFuture<'borrow, Result<CredentialSnapshot, CredentialCacheError>> {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }
}

// the preview loads no custom code, so both hosts refuse to load a module
impl ModuleHost for Offline {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Err(SandboxError::Failed(LoadFailure::MissingFunction))
    }
}
impl SandboxHost for Offline {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn SandboxModule>, SandboxError<LoadFailure>> {
        Err(SandboxError::Failed(LoadFailure::NotCallable))
    }
}

fn usage_cache() -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1024_i64, Arc::new(|| 0.0_f64)).unwrap();
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings::from_environment(&BTreeMap::<String, String>::new()),
    ))
}

fn outbound() -> (ProxiedClient, AwsCredentialChain, TlsPolicy) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let secrets = Arc::new(SecretLookup::environment_only());
    let aws = AwsCredentialChain::from_environment(BTreeMap::new(), &client, secrets).unwrap();
    let tls = TlsPolicy {
        verification: Verification::Enabled,
        ca_file: None,
        certificate: None,
        http2: false,
        ecdh_curve: None,
        user_agent: "preview".to_owned(),
    };
    (client, aws, tls)
}

// the preview's tests read no tool call, so every key gets the open view
struct OpenToolCalls(ToolCallStore);

impl CallerToolCalls for OpenToolCalls {
    fn for_key(&self, _auth: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        self.0.for_caller(&ToolCallCaller::Unauthenticated)
    }
}

fn tool_calls() -> Arc<dyn CallerToolCalls> {
    let store = ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap();
    Arc::new(OpenToolCalls(store))
}

fn no_secrets() -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    }
}

fn ports() -> ClassPorts {
    let (client, aws, tls) = outbound();
    ClassPorts {
        stream_parts: load_stream_parts(Uuid::new_v4).unwrap(),
        client,
        tls,
        token: PreCallToken("preview".to_owned()),
        secrets: no_secrets(),
        embedder: Arc::default(),
        tool_calls: tool_calls(),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: Arc::new(Offline),
        sink: Arc::new(NoSpans),
        usage_cache: usage_cache(),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        global_keys: GlobalApiKeys::default(),
        strict_modes: false,
        aws,
        vertex: VertexCredentials {
            clock: Arc::new(Offline),
            executor: Arc::new(Offline),
        },
        catalog: Arc::new(ModelCatalog::default()),
        routes: Arc::new(RouteCatalog {
            source: String::new(),
            call_types: Vec::new(),
            routes: Vec::new(),
        }),
        legacy_guardrails: legacy_guardrails::Settings::default(),
        add_function_to_prompt: false,
        custom_code: CustomCodeHosts {
            module: Arc::new(Offline),
            sandbox: Arc::new(Offline),
        },
        mcp: McpPorts::default(),
        completion: CompletionSlot::new(),
        decisions: Arc::new(DecisionsSlot::new()),
    }
}

pub(super) fn offline() -> GuardrailClasses<DatabaseGuardrailRows> {
    let store = Arc::new(ClassStore::new(ports()));
    let factories = GuardrailFactories::new(
        Arc::new(StoreToolPolicies {
            registry: Arc::default(),
        }),
        Arc::new(AuthToolNames::new().unwrap()),
    )
    .with_classes(Arc::<ClassStore>::clone(&store));
    let handler = InMemoryGuardrailHandler::new(
        factories,
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
        HandlerSettings::default(),
    );
    let rows = DatabaseGuardrailRows::new(
        Arc::default(),
        Arc::default(),
        Arc::default(),
        Arc::new(|_name| panic!("preview wrote to the registry")),
    );
    let runtime = GuardrailRuntime::new(handler, GuardrailRegistry::new(rows));
    GuardrailClasses::new(Arc::new(runtime), store)
}
