#![cfg(test)]

mod callbacks;
mod classes;
mod live_hooks;
mod live_secrets;
mod management;
mod pipeline;
mod registry;
mod semantic;
pub(super) mod test_ports;
mod tool_calls;
mod transport;

use std::collections::BTreeMap;
use std::future::pending;
use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_params::Settings;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::ToolInputPolicy;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_registry::ports::HookPorts;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_semantic::{EmbedError, Vector};
use futures_util::future::BoxFuture;

pub(super) use self::live_hooks::NoAssembly;
use self::management::TestRows;
use self::test_ports::{VENDOR_SECRETS, ports, test_secrets};
use super::classes::{ClassStore, GuardrailClasses};
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::semantic::GuardEmbedder;
use crate::guardrail_ports::tool_policy::{AuthToolNames, StoreToolPolicies};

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

pub(super) fn runtime(ports: ClassPorts) -> (Arc<GuardrailRuntime<TestRows>>, Arc<ClassStore>) {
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
        secrets: ports.secrets.clone(),
        environment: Arc::new(BTreeMap::<String, String>::new()),
        router_present: true,
        slot: Arc::new(JwtSignerSlot::new()),
        registered: Arc::default(),
        client: ports.client.client.clone(),
    });
    let secrets = ports.secrets.clone();
    let classes = Arc::new(ClassStore::new(ports));
    let handler = InMemoryGuardrailHandler::new(
        factories.with_classes(Arc::<ClassStore>::clone(&classes)),
        secrets,
        HandlerSettings::default(),
    );
    let runtime = GuardrailRuntime::new(handler, GuardrailRegistry::new(TestRows::default()));
    (Arc::new(runtime), classes)
}

pub(super) const PERMISSION: &str = r#"{"guardrail":"tool_permission","mode":["pre_call","post_call"],"default_on":true,"run_in_parallel":true,"scan_raw_request":true}"#;
const POLICY: &str = r#"{"guardrail":"tool_policy","mode":"pre_call"}"#;
const SEMANTIC: &str = concat!(
    r#"{"guardrail":"semantic_guard","mode":"pre_call","embedding_model":"guard-model","#,
    r#""custom_routes":[{"route_name":"alerts","utterances":["example"]}]}"#
);

pub(super) fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

pub(super) fn row_named(id: &str, name: &str, params: &str) -> Guardrail {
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

pub(super) fn row(id: &str, params: &str) -> Guardrail {
    row_named(id, &format!("guard-{id}"), params)
}

async fn install_named(runtime: &GuardrailRuntime<TestRows>, id: &str, name: &str, params: &str) {
    let guardrail = row_named(id, name, params);
    initialize_guardrail(
        runtime.handler(),
        guardrail,
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
}

pub(super) async fn install(runtime: &GuardrailRuntime<TestRows>, id: &str, params: &str) {
    install_named(runtime, id, &format!("guard-{id}"), params).await;
}

async fn loaded_classes(id: &str, params: &str) -> Arc<GuardrailClasses<TestRows>> {
    let mut settings = ports();
    settings.secrets = test_secrets(VENDOR_SECRETS);
    let (held, store) = runtime(settings);
    install(&held, id, params).await;
    Arc::new(GuardrailClasses::new(held, store))
}

async fn semantic_classes(params: &str) -> Arc<GuardrailClasses<TestRows>> {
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
) -> (Arc<GuardrailClasses<TestRows>>, Arc<LiveGuardrail>) {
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
    LiveGuardrail::build(&marker, &store.ports).await.unwrap()
}

// mcp_security stays NotBuilt until B3815, so a config naming it still stops startup with the kind named
#[tokio::test]
async fn classes_startup_failures_mcp_security() {
    let (held, _store) = runtime(ports());
    let config = Settings {
        guardrails: vec![row(
            "broken",
            r#"{"guardrail":"mcp_security","mode":"pre_call"}"#,
        )],
        rejected: Vec::new(),
    };
    let message = start_from_config(&held, &config)
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("guard-broken"), "{message}");
    assert!(
        message.contains("guardrail mcp_security has no runtime"),
        "{message}"
    );
}
