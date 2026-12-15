#![cfg(test)]

mod callbacks;
mod classes;
mod live_hooks;
mod pipeline;
mod registry;
mod semantic;
mod transport;

use std::collections::BTreeMap;
use std::future::{Future, pending, ready};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_config::sections::{local_ttl_cache, presidio_runtime, xecguard_runtime};
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::ToolInputPolicy;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_registry::rows::{
    GuardrailRow, GuardrailRows, GuardrailUpdate, NewGuardrailRow, RowsError,
};
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::hook_registry::ports::HookPorts;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;
use secrecy::SecretString;

use super::classes::{ClassStore, GuardrailClasses};
use super::live::{ClassPorts, LiveGuardrail};
use super::semantic::{EmbedderSlot, GuardEmbedder};
use crate::guardrail_ports::tool_policy::{AuthToolNames, StoreToolPolicies};
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

struct TestClock;

impl InvocationClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

#[derive(Default)]
struct Embeddings {
    batches: Mutex<Vec<Vec<String>>>,
}

impl GuardEmbedder for Embeddings {
    fn embed<'call>(
        &'call self,
        model: &'call str,
        texts: &'call [String],
    ) -> BoxFuture<'call, Result<Vec<Vector>, EmbedError>> {
        Box::pin(async move {
            assert_eq!(model, "guard-model");
            self.batches.lock().unwrap().push(texts.to_vec());
            let mut vectors = Vec::new();
            for text in texts {
                vectors.push(match text.as_str() {
                    "orthogonal" => vec![0.0_f64, 1.0_f64],
                    "missing" => return Ok(Vec::new()),
                    "bad" => vec![0.0_f64, 0.0_f64],
                    "error" => return Err(EmbedError::Other("private details".to_owned())),
                    "stall" => return pending().await,
                    _ => vec![1.0_f64, 0.0_f64],
                });
            }
            Ok(vectors)
        })
    }
}

struct NoRows;

impl GuardrailRows for NoRows {
    fn create(
        &self,
        _row: NewGuardrailRow,
    ) -> impl Future<Output = Result<GuardrailRow, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn delete(&self, _id: &str) -> impl Future<Output = Result<(), RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn update(
        &self,
        _id: &str,
        _row: GuardrailUpdate,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Err(RowsError::MissingRow))
    }
    fn find_active(&self) -> impl Future<Output = Result<Vec<GuardrailRow>, RowsError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn find_by_id(
        &self,
        _id: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(None))
    }
    fn find_by_name(
        &self,
        _name: &str,
    ) -> impl Future<Output = Result<Option<GuardrailRow>, RowsError>> + Send {
        ready(Ok(None))
    }
}

struct TestSecrets {
    presidio: bool,
    vendor: bool,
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

fn ports() -> ClassPorts {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    ClassPorts {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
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

fn runtime(ports: ClassPorts) -> (Arc<GuardrailRuntime<NoRows>>, Arc<ClassStore>) {
    let mut store = ToolPolicyRegistry {
        input_policies: BTreeMap::new(),
        output_policies: BTreeMap::new(),
        blocked_tools_by_permission: BTreeMap::new(),
        initialized: true,
    };
    store
        .input_policies
        .insert("delete".to_owned(), ToolInputPolicy::Blocked);
    let factories = GuardrailFactories::new(
        Arc::new(StoreToolPolicies {
            registry: Arc::new(Mutex::new(store)),
        }),
        Arc::new(AuthToolNames::new().unwrap()),
    )
    .with_hooks(HookPorts {
        secrets: Arc::clone(&ports.secrets),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        router_present: true,
        slot: Arc::new(JwtSignerSlot::new()),
        registered: Arc::default(),
        client: ports.client.client.clone(),
    });
    let classes = Arc::new(ClassStore::new(ports));
    let handler = InMemoryGuardrailHandler::new(
        factories.with_classes(Arc::<ClassStore>::clone(&classes)),
        Box::new(BTreeMap::<String, String>::new()),
        HandlerSettings::default(),
    );
    let runtime = GuardrailRuntime::new(handler, GuardrailRegistry::new(NoRows));
    (Arc::new(runtime), classes)
}

const PERMISSION: &str = r#"{"guardrail":"tool_permission","mode":["pre_call","post_call"],"default_on":true,"run_in_parallel":true,"scan_raw_request":true}"#;
const POLICY: &str = r#"{"guardrail":"tool_policy","mode":"pre_call"}"#;
const SEMANTIC: &str = concat!(
    r#"{"guardrail":"semantic_guard","mode":"pre_call","embedding_model":"guard-model","#,
    r#""custom_routes":[{"route_name":"alerts","utterances":["example"]}]}"#
);

fn row_named(id: &str, name: &str, params: &str) -> Guardrail {
    Guardrail {
        guardrail_id: Some(id.to_owned()),
        guardrail_name: name.to_owned(),
        litellm_params: decode_litellm_params(params.as_bytes()).unwrap(),
        guardrail_info: None,
        policy_template: None,
        created_at: None,
        updated_at: None,
        team_id: None,
    }
}

fn row(id: &str, params: &str) -> Guardrail {
    row_named(id, &format!("guard-{id}"), params)
}

async fn install_named(runtime: &GuardrailRuntime<NoRows>, id: &str, name: &str, params: &str) {
    let guardrail = row_named(id, name, params);
    let mut handler = runtime.handler().write().await;
    handler
        .initialize_guardrail(guardrail, GuardrailDefinitionLocation::Config)
        .unwrap();
}

async fn install(runtime: &GuardrailRuntime<NoRows>, id: &str, params: &str) {
    install_named(runtime, id, &format!("guard-{id}"), params).await;
}

async fn loaded_classes(id: &str, params: &str) -> Arc<GuardrailClasses<NoRows>> {
    let mut settings = ports();
    settings.secrets = Arc::new(TestSecrets {
        presidio: false,
        vendor: true,
    });
    let (held, store) = runtime(settings);
    install(&held, id, params).await;
    Arc::new(GuardrailClasses::new(held, store))
}

async fn semantic_classes(params: &str) -> Arc<GuardrailClasses<NoRows>> {
    let classes = loaded_classes("routing", params).await;
    classes
        .embedder()
        .set(Arc::new(Embeddings::default()))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    classes
}

async fn semantic_guard(params: &str) -> Arc<LiveGuardrail> {
    semantic_classes(params)
        .await
        .live("routing")
        .await
        .unwrap()
}

async fn vendor_classes(
    id: &str,
    params: &str,
) -> (Arc<GuardrailClasses<NoRows>>, Arc<LiveGuardrail>) {
    let classes = loaded_classes(id, params).await;
    let live = classes.live(id).await.unwrap();
    (classes, live)
}

async fn compression_live(settings: ClassPorts) -> LiveGuardrail {
    let (held, store) = runtime(settings);
    install(&held, "marker", POLICY).await;
    let mut callback = held
        .handler()
        .read()
        .await
        .all_callbacks()
        .next()
        .unwrap()
        .base
        .clone();
    callback.settings.guardrail_name = Some("compress".to_owned());
    let marker = GuardrailCallback {
        base: callback,
        spec: CallbackSpec::Compression(CompressionKind::Headroom),
        scoping: CallbackScoping::default(),
    };
    LiveGuardrail::build(&marker, &store.ports).unwrap()
}
