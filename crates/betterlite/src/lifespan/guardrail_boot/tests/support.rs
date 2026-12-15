#![allow(
    clippy::disallowed_types,
    reason = "the rows receive start's shared store slot, which stays empty until the database opens"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_identity::item::CallbackArgs;
use betterlite_config::sections::{local_ttl_cache, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_startup::error::StartupError;
use betterlite_guardrails::guardrail_startup::legacy::{LegacyCallbackStarter, LegacyPlan};
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup as GuardrailSecrets;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_guardrails::guardrail_dispatch::classes::ClassStore;
use betterlite_server_guardrails::guardrail_dispatch::live::ClassPorts;
use betterlite_server_guardrails::guardrail_dispatch::semantic::EmbedderSlot;
use betterlite_server_guardrails::guardrails::catalog_apply::ports::NoSpans;
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use secrecy::SecretString;

use super::super::{GuardrailBoot, GuardrailBootInputs, boot_guardrails};
use crate::lifespan::router_boot::tests::support::environment;

struct TestClock;

impl InvocationClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct TestSecrets;

impl GuardrailSecrets for TestSecrets {
    fn get_secret_str(&self, _name: &str) -> Option<SecretString> {
        None
    }
}

fn ports() -> ClassPorts {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    ClassPorts {
        client: ProxiedClient::outbound(&Arc::new(policy)).expect("the client builds"),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "betterlite".to_owned(),
        },
        token: PreCallToken("test-token".to_owned()),
        secrets: Arc::new(TestSecrets),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: Arc::new(TestClock),
        sink: Arc::new(NoSpans),
        embedder: Arc::new(EmbedderSlot::new()),
        tool_cache: Arc::new(DualLocalCache::new(
            None,
            None,
            &local_ttl_cache::Settings::default(),
            Arc::new(|| 0.0_f64),
            Diagnostics {
                redactor: Arc::new(redactor),
                emit: Arc::new(|_event| {}),
            },
        )),
    }
}

pub(crate) fn class_store() -> Arc<ClassStore> {
    Arc::new(ClassStore::new(ports()))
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
    let inputs = GuardrailBootInputs {
        config,
        environment: variables,
        tool_policies: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        classes: class_store(),
        store_slot: Arc::new(OnceLock::new()),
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
