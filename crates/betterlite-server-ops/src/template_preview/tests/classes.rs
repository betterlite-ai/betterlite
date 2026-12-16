use std::{collections::BTreeMap, sync::Arc, time::SystemTime};

use betterlite_config::{
    proxy::ProxyPolicy,
    sections::{local_ttl_cache, presidio_runtime, xecguard_runtime},
    tls::{TlsPolicy, Verification},
    types::ProxyTrust,
};
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_guardrails::{
    guardrail_deployment::markers::PreCallToken,
    guardrail_registry::{
        build::GuardrailFactories,
        handler::{HandlerSettings, InMemoryGuardrailHandler},
        postgres_rows::DatabaseGuardrailRows,
        registry::GuardrailRegistry,
    },
    guardrail_startup::runtime::GuardrailRuntime,
    hook_initializers::secret_lookup::SecretLookup,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_guardrails::{
    guardrail_dispatch::{
        classes::{ClassStore, GuardrailClasses},
        live::ClassPorts,
    },
    guardrail_ports::tool_policy::{AuthToolNames, StoreToolPolicies},
    guardrails::{catalog_apply::ports::NoSpans, unified_guardrail::apply_record::InvocationClock},
};
use secrecy::SecretString;

struct Offline;

impl SecretLookup for Offline {
    fn get_secret_str(&self, _name: &str) -> Option<SecretString> {
        None
    }
}
impl InvocationClock for Offline {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

fn ports() -> ClassPorts {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let cache = DualLocalCache::new(
        None,
        None,
        &local_ttl_cache::Settings::default(),
        Arc::new(|| 0.0_f64),
        Diagnostics {
            redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
            emit: Arc::new(drop),
        },
    );
    ClassPorts {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "preview".to_owned(),
        },
        token: PreCallToken("preview".to_owned()),
        secrets: Arc::new(Offline),
        embedder: Arc::default(),
        tool_cache: Arc::new(cache),
        presidio: presidio_runtime::Settings::default(),
        xecguard: xecguard_runtime::Settings::default(),
        clock: Arc::new(Offline),
        sink: Arc::new(NoSpans),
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
        Box::new(BTreeMap::<String, String>::new()),
        HandlerSettings::default(),
    );
    let rows = DatabaseGuardrailRows::new(
        Arc::default(),
        Arc::default(),
        Arc::new(|_name| panic!("preview wrote to the registry")),
    );
    let runtime = GuardrailRuntime::new(handler, GuardrailRegistry::new(rows));
    GuardrailClasses::new(Arc::new(runtime), store)
}
