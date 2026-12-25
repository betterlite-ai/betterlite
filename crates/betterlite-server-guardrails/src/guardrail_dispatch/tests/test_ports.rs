use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::EndUserObjectError;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::{legacy_guardrails, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::caller_store::{
    ToolCallCaller, ToolCallIdentity, ToolCallStore,
};
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_guardrails::custom_code::runtime::{
    CallArguments, CallOutput, LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::sandbox::CompiledProgram;
use betterlite_guardrails::custom_code_execution::sandbox::globals::SandboxGlobals;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::mcp_end_user_permission::ports::{
    AccessGroupServers, EndUserPermissions,
};
use betterlite_guardrails::mcp_security::ports::RegisteredServers;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use futures_util::future::BoxFuture;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use super::super::ports::{
    CallerToolCalls, ClassPortInputs, ClassPorts, CustomCodeHosts, McpPorts, StreamParts,
    VertexCredentials, load_stream_parts,
};
use super::super::semantic::EmbedderSlot;
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::custom_code_test::run::{SandboxHost, SandboxModule};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

struct TestClock;

impl InvocationClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

impl CredentialClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct NoVertexCredentials;

impl CredentialExecutor for NoVertexCredentials {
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

pub(in crate::guardrail_dispatch) const PRESIDIO_BASES: &[(&str, &str)] = &[
    ("PRESIDIO_ANALYZER_API_BASE", "https://example.test"),
    ("PRESIDIO_ANONYMIZER_API_BASE", "https://example.test"),
];

pub(in crate::guardrail_dispatch) const VENDOR_SECRETS: &[(&str, &str)] = &[
    ("TYPESAFE_API_KEY", "from-lookup"),
    ("VIGIL_GUARD_API_KEY", "from-lookup"),
    ("TYPESAFE_API_BASE", "https://lookup.test/"),
    ("VIGIL_GUARD_URL", "https://lookup.test/"),
];

pub(in crate::guardrail_dispatch) fn entries(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// a lookup with no manager over the test's own live map
pub(in crate::guardrail_dispatch) fn test_secrets(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(entries(pairs))),
    }
}

// each key's api_key is its own tenant, and a caller without one reads the open view
pub(crate) struct KeyedToolCalls {
    pub(crate) store: ToolCallStore,
}

impl CallerToolCalls for KeyedToolCalls {
    fn for_key(&self, auth: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        let tenant = auth.and_then(|held| account_limits(held).hashed_api_key);
        let caller = tenant.map_or(ToolCallCaller::Unauthenticated, |hashed| {
            ToolCallCaller::Authenticated(ToolCallIdentity {
                tenant: Some(hashed),
                user_id: None,
                team_id: None,
            })
        });
        self.store.for_caller(&caller)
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
        user_agent: "betterlite".to_owned(),
    };
    (client, aws, tls)
}

const fn fixed_id() -> Uuid {
    Uuid::from_u128(0x3813)
}

pub(in crate::guardrail_dispatch) fn stream_parts() -> Arc<StreamParts> {
    load_stream_parts(fixed_id).unwrap()
}

pub(in crate::guardrail_dispatch) fn clock() -> Arc<dyn InvocationClock> {
    Arc::new(TestClock)
}

pub(crate) fn keyed_store() -> Arc<KeyedToolCalls> {
    Arc::new(KeyedToolCalls {
        store: ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap(),
    })
}

// a key whose api_key is its tool-call tenant under KeyedToolCalls
pub(crate) fn tenant_key(secret: &str) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String(secret.to_owned()))]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(crate) fn store_lookup_call(view: &DualLocalCache) {
    let write = CacheWrite {
        key: "call_1".to_owned(),
        value: ToolCallRecord {
            id: "call_1".to_owned(),
            kind: "function".to_owned(),
            function: FunctionRecord {
                name: "lookup".to_owned(),
                arguments: Json::Text(r#"{"city":"Paris"}"#.to_owned()),
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    };
    store_tool_calls(view, vec![write]);
}

// a Responses request that sends only the output of the stored call_1
pub(crate) fn tool_output_request() -> Object {
    serde_json::from_str(
        r#"{"model":"m","input":[{"type":"function_call_output","call_id":"call_1","output":"the tool output"}]}"#,
    )
    .unwrap()
}

// every load records the source it was handed, and every call records its arguments and answers the scripted reply
pub(in crate::guardrail_dispatch) struct RecordingModuleHost {
    pub(in crate::guardrail_dispatch) reply: GuardrailValue,
    pub(in crate::guardrail_dispatch) sources: Mutex<Vec<String>>,
    pub(in crate::guardrail_dispatch) calls: Arc<Mutex<Vec<CallArguments>>>,
}

struct RecordedModule {
    reply: GuardrailValue,
    calls: Arc<Mutex<Vec<CallArguments>>>,
}

impl RecordingModuleHost {
    fn record(&self, program: &CompiledProgram) -> RecordedModule {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(program.original.clone());
        RecordedModule {
            reply: self.reply.clone(),
            calls: Arc::clone(&self.calls),
        }
    }
}

impl ModuleHost for RecordingModuleHost {
    fn load(
        &self,
        program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Ok(Box::new(self.record(program)))
    }
}

impl LoadedModule for RecordedModule {
    fn call(&self, arguments: CallArguments) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(arguments);
        Ok(CallOutput::Value(self.reply.clone()))
    }
}

struct RecordedSandboxModule(RecordedModule);

// like the production host, the one fake serves the test route too, and its loads land in the same record
impl SandboxHost for RecordingModuleHost {
    fn load(
        &self,
        program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn SandboxModule>, SandboxError<LoadFailure>> {
        Ok(Box::new(RecordedSandboxModule(self.record(program))))
    }
}

impl SandboxModule for RecordedSandboxModule {
    fn call(
        &self,
        _inputs: GuardrailValue,
        _request_data: GuardrailValue,
        _input_type: &str,
    ) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        Ok(CallOutput::Value(self.0.reply.clone()))
    }
}

// the host comes back too, so a test can read what the held guardrail loaded and called
pub(in crate::guardrail_dispatch) fn code_hosts(
    reply: GuardrailValue,
) -> (Arc<RecordingModuleHost>, CustomCodeHosts) {
    let host = Arc::new(RecordingModuleHost {
        reply,
        sources: Mutex::new(Vec::new()),
        calls: Arc::default(),
    });
    let hosts = CustomCodeHosts {
        module: Arc::<RecordingModuleHost>::clone(&host),
        sandbox: Arc::<RecordingModuleHost>::clone(&host),
    };
    (host, hosts)
}

// the MCP ports' scripted answers, with every end user, access group list and registry read the guardrails asked for
#[derive(Default)]
pub(in crate::guardrail_dispatch) struct RecordingMcp {
    pub(in crate::guardrail_dispatch) end_user: Option<LiteLLMEndUserTable>,
    pub(in crate::guardrail_dispatch) group_servers: Vec<String>,
    pub(in crate::guardrail_dispatch) registered: BTreeSet<String>,
    pub(in crate::guardrail_dispatch) users: Mutex<Vec<String>>,
    pub(in crate::guardrail_dispatch) groups: Mutex<Vec<Vec<String>>>,
    pub(in crate::guardrail_dispatch) registry_reads: AtomicUsize,
}

impl RecordingMcp {
    pub(in crate::guardrail_dispatch) fn new(
        end_user: Option<LiteLLMEndUserTable>,
        group_servers: Vec<String>,
        registered: BTreeSet<String>,
    ) -> Self {
        Self {
            end_user,
            group_servers,
            registered,
            users: Mutex::default(),
            groups: Mutex::default(),
            registry_reads: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl EndUserPermissions for RecordingMcp {
    async fn end_user(
        &self,
        end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        self.users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(end_user_id.to_owned());
        Ok(self.end_user.clone())
    }
}

#[async_trait]
impl AccessGroupServers for RecordingMcp {
    async fn servers(&self, access_groups: &[String]) -> Vec<String> {
        self.groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(access_groups.to_vec());
        self.group_servers.clone()
    }
}

#[async_trait]
impl RegisteredServers for RecordingMcp {
    async fn server_ids(&self) -> BTreeSet<String> {
        self.registry_reads.fetch_add(1, Ordering::Relaxed);
        self.registered.clone()
    }
}

pub(in crate::guardrail_dispatch) fn mcp_ports(fake: &Arc<RecordingMcp>) -> McpPorts {
    McpPorts {
        end_users: Arc::<RecordingMcp>::clone(fake),
        access_groups: Arc::<RecordingMcp>::clone(fake),
        servers: Arc::<RecordingMcp>::clone(fake),
    }
}

pub(in crate::guardrail_dispatch) fn inputs() -> ClassPortInputs {
    let (client, aws, tls) = outbound();
    ClassPortInputs {
        client,
        tls,
        token: PreCallToken("test-token".to_owned()),
        secrets: test_secrets(PRESIDIO_BASES),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: clock(),
        sink: Arc::new(NoSpans),
        embedder: Arc::new(EmbedderSlot::new()),
        tool_calls: keyed_store(),
        usage_cache: usage_cache(),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        global_keys: GlobalApiKeys::default(),
        strict_modes: false,
        aws,
        vertex: VertexCredentials {
            clock: Arc::new(TestClock),
            executor: Arc::new(NoVertexCredentials),
        },
        catalog: Arc::new(ModelCatalog::default()),
        routes: Arc::new(RouteCatalog {
            source: String::new(),
            call_types: Vec::new(),
            routes: Vec::new(),
        }),
        legacy_guardrails: legacy_guardrails::Settings::default(),
        add_function_to_prompt: false,
        custom_code: code_hosts(GuardrailValue::Null).1,
        mcp: McpPorts::default(),
    }
}

pub(in crate::guardrail_dispatch) fn ports() -> ClassPorts {
    inputs().with_stream_parts(stream_parts())
}
