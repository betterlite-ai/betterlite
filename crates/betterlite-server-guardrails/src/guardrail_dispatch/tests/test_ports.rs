use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::{legacy_guardrails, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_results::caller_store::{
    ToolCallCaller, ToolCallIdentity, ToolCallStore,
};
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::SecretLookup as AwsSecrets;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use futures_util::future::BoxFuture;
use secrecy::SecretString;
use uuid::Uuid;

use super::super::ports::{
    CallerToolCalls, ClassPortInputs, ClassPorts, StreamParts, VertexCredentials, load_stream_parts,
};
use super::super::semantic::EmbedderSlot;
use crate::guardrails::catalog_apply::ports::NoSpans;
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

pub(in crate::guardrail_dispatch) struct TestSecrets {
    pub(in crate::guardrail_dispatch) presidio: bool,
    pub(in crate::guardrail_dispatch) vendor: bool,
}

impl SecretLookup for TestSecrets {
    fn get_secret_str(&self, name: &str) -> Option<SecretString> {
        let value = match name {
            "PRESIDIO_ANALYZER_API_BASE" | "PRESIDIO_ANONYMIZER_API_BASE" if self.presidio => {
                "https://example.test"
            }
            "TYPESAFE_API_KEY" | "VIGIL_GUARD_API_KEY" if self.vendor => "from-lookup",
            "TYPESAFE_API_BASE" | "VIGIL_GUARD_URL" if self.vendor => "https://lookup.test/",
            _ => return None,
        };
        Some(SecretString::from(value))
    }
}

// each key's api_key is its own tenant, and a caller without one reads the open view
pub(in crate::guardrail_dispatch) struct KeyedToolCalls {
    pub(in crate::guardrail_dispatch) store: ToolCallStore,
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

fn outbound() -> (ProxiedClient, AwsCredentialChain) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let secrets = Arc::new(AwsSecrets::environment_only());
    let aws = AwsCredentialChain::from_environment(BTreeMap::new(), &client, secrets).unwrap();
    (client, aws)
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

fn tool_calls() -> Arc<dyn CallerToolCalls> {
    Arc::new(KeyedToolCalls {
        store: ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap(),
    })
}

pub(in crate::guardrail_dispatch) fn inputs() -> ClassPortInputs {
    let (client, aws) = outbound();
    ClassPortInputs {
        client,
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "betterlite".to_owned(),
        },
        token: PreCallToken("test-token".to_owned()),
        secrets: Arc::new(TestSecrets {
            presidio: true,
            vendor: false,
        }),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: clock(),
        sink: Arc::new(NoSpans),
        embedder: Arc::new(EmbedderSlot::new()),
        tool_calls: tool_calls(),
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
    }
}

pub(in crate::guardrail_dispatch) fn ports() -> ClassPorts {
    inputs().with_stream_parts(stream_parts())
}
