#![allow(
    clippy::disallowed_types,
    reason = "the rows receive start's shared store slot, which stays empty until the database opens"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_identity::item::CallbackArgs;
use betterlite_config::sections::{legacy_guardrails, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::custom_code::runtime::{
    LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::sandbox::CompiledProgram;
use betterlite_guardrails::custom_code_execution::sandbox::globals::SandboxGlobals;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_startup::error::StartupError;
use betterlite_guardrails::guardrail_startup::legacy::{LegacyCallbackStarter, LegacyPlan};
use betterlite_guardrails::openai_moderation::GlobalApiKeys;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_server::proxy_logging::session_hooks::fields::CallerToolCallStore;
use betterlite_server::server::chat_setup::vertex_embedding::credential_parts;
use betterlite_server_guardrails::guardrail_dispatch::ports::{
    ClassPortInputs, CustomCodeHosts, VertexCredentials,
};
use betterlite_server_guardrails::guardrail_dispatch::semantic::EmbedderSlot;
use betterlite_server_guardrails::guardrails::catalog_apply::ports::NoSpans;
use betterlite_server_guardrails::guardrails::custom_code_test::run::{SandboxHost, SandboxModule};
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use tokio::sync::Mutex as AsyncMutex;

use super::super::{GuardrailBoot, GuardrailBootInputs, boot_guardrails};
use crate::lifespan::router_boot::tests::support::environment;

struct TestClock;

impl InvocationClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// the boot tests configure no custom code guardrail, so their hosts never start Python
struct NoPython;

impl ModuleHost for NoPython {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Err(SandboxError::Failed(LoadFailure::Runtime(RuntimeFailure {
            message: "the boot tests start no Python".to_owned(),
        })))
    }
}

impl SandboxHost for NoPython {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn SandboxModule>, SandboxError<LoadFailure>> {
        Err(SandboxError::Failed(LoadFailure::NotCallable))
    }
}

fn tool_calls() -> Arc<CallerToolCallStore> {
    Arc::new(CallerToolCallStore {
        store: Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).expect("the store builds")),
        master_key: false,
    })
}

fn usage_cache() -> Arc<DualCache<LocalMemoryOps>> {
    let memory =
        LocalMemoryOps::new(1024_i64, Arc::new(|| 0.0_f64)).expect("the usage cache builds");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings::from_environment(&BTreeMap::<String, String>::new()),
    ))
}

fn outbound() -> (ProxiedClient, AwsCredentialChain, TlsPolicy) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds");
    let secrets = Arc::new(SecretLookup::environment_only());
    let aws = AwsCredentialChain::from_environment(BTreeMap::new(), &client, secrets)
        .expect("the AWS credential chain builds");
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

// the live map holds the variables, as Started's LiveSecrets holds the environment and the database overlay
pub(crate) fn class_ports(variables: &BTreeMap<String, String>) -> ClassPortInputs {
    let (client, aws, tls) = outbound();
    let (vertex_clock, executor) = credential_parts(&config_from("{}"), &client, &aws);
    ClassPortInputs {
        client,
        tls,
        token: PreCallToken("test-token".to_owned()),
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(variables.clone())),
        },
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: Arc::new(TestClock),
        sink: Arc::new(NoSpans),
        embedder: Arc::new(EmbedderSlot::new()),
        tool_calls: tool_calls(),
        usage_cache: usage_cache(),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        global_keys: GlobalApiKeys::default(),
        strict_modes: false,
        aws,
        vertex: VertexCredentials {
            clock: vertex_clock,
            executor,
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
            module: Arc::new(NoPython),
            sandbox: Arc::new(NoPython),
        },
    }
}

#[test]
fn guardrail_stream_parts_build_the_bundled_counter_and_redactor() {
    let parts = super::super::super::guardrail_classes::stream_parts()
        .expect("the bundled stream services build");
    assert!(format!("{:?}", parts.counter.engine).contains("Tiktoken"));
    assert_eq!(
        parts
            .redactor
            .redact_string("api_key='sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"),
        "REDACTED'"
    );
}

pub(crate) fn config_with_lookup(source: &str, pairs: &[(&str, &str)]) -> Config {
    ConfigLoader {
        lookup: environment(pairs),
    }
    .load(source)
    .expect("the config loads")
}

pub(crate) fn config_from(source: &str) -> Config {
    config_with_lookup(source, &[])
}

pub(crate) fn boot_guardrail_config(
    config: &Config,
    variables: &BTreeMap<String, String>,
) -> GuardrailBoot {
    boot_with_ports(config, class_ports(variables))
}

pub(crate) fn boot_with_ports(config: &Config, class_ports: ClassPortInputs) -> GuardrailBoot {
    let inputs = GuardrailBootInputs {
        config,
        tool_policies: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        class_ports,
        jwt_signer: Arc::default(),
        router_present: true,
        store_slot: Arc::new(OnceLock::new()),
        reader_slot: Arc::new(OnceLock::new()),
        availability: Arc::new(Availability::default()),
        usage: Arc::new(Mutex::new(None)),
    };
    boot_guardrails(inputs).expect("the guardrails boot")
}

pub(crate) struct FakeStarter {
    started: Vec<String>,
    pub(crate) calls: Vec<LegacyPlan>,
    pub(crate) fail: bool,
}

impl FakeStarter {
    pub(crate) fn with_started(started: &[&str]) -> Self {
        Self {
            started: started.iter().map(|name| (*name).to_owned()).collect(),
            calls: Vec::new(),
            fail: false,
        }
    }
}

impl LegacyCallbackStarter for FakeStarter {
    fn is_started(&self, callback: &str) -> bool {
        self.started.iter().any(|name| name == callback)
    }

    fn start(
        &mut self,
        callbacks: &[String],
        callback_args: &CallbackArgs,
    ) -> Result<(), StartupError> {
        self.calls.push(LegacyPlan {
            callbacks: callbacks.to_vec(),
            callback_args: callback_args.clone(),
        });
        if self.fail {
            return Err(StartupError::Legacy {
                message: "boom".to_owned(),
            });
        }
        Ok(())
    }
}
