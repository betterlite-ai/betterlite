use async_trait::async_trait;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::auto_router_compression::Context;
use betterlite_router::auto_router_compression::routing::ReadThrough as _;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_server_base::registry_read_through::lookup::GuardrailLookup;
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::task::TaskTracker;

use super::super::compression::{RequestGuardrails, RoutingLookup};
use super::super::pre_call_hook_ports;
use super::support::{
    BlockingGuardrail, TestKey, data, install_pre_call, key, register, router, server_state,
};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

const AFTER_PRE_CALL: &str = r#"{
    "model": "route",
    "metadata": {"guardrails": ["compact"], "applied_guardrails": ["compact"]}
}"#;

fn guardrail(name: &str) -> GuardrailCallback {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), true).unwrap();
    base.settings.guardrail_name = Some(name.to_owned());
    GuardrailCallback {
        base,
        spec: CallbackSpec::Compression(CompressionKind::Headroom),
        scoping: CallbackScoping::default(),
    }
}

fn state_with_team_markers() -> Arc<ServerState> {
    let state = server_state();
    let mut proxy = router(&[super::PLAIN]);
    Arc::make_mut(proxy.indexes.get_mut().unwrap())
        .aliases
        .insert("route".to_owned(), AliasTarget::Name("shared".to_owned()));
    let mut catalog = (*proxy.catalog_snapshot()).clone();
    for (team, choice) in [("other", "none"), ("owner", "compact")] {
        catalog.push(DeploymentSpec {
            model_name: format!("{team}-private"),
            litellm_params: serde_json::from_str(&format!(
                r#"{{"model":"auto_router/x","auto_router_model_compression":"{choice}"}}"#,
            ))
            .unwrap(),
            model_info: serde_json::from_str(&format!(
                r#"{{"team_id":"{team}","team_public_model_name":"shared"}}"#,
            ))
            .unwrap(),
            extra: JsonObject::new(),
        });
    }
    *proxy.catalog.write().unwrap() = Arc::new(catalog);
    assert!(state.shared.router.install(proxy));
    state
}

#[tokio::test]
async fn arms_and_filters_the_current_request_only() {
    let tasks = TaskTracker::new();
    let state = state_with_team_markers();
    let _hook = install_pre_call(&state.shared.proxy_logging);
    register(&state.shared.proxy_logging, Arc::new(BlockingGuardrail));
    let guards = [guardrail("compact"), guardrail("blocking-guardrail")];
    let request = RequestGuardrails {
        active: guards.iter().collect(),
        authority: Authority {
            team_id: Some("owner"),
            proxy_admin: false,
        },
    };
    let ports = pre_call_hook_ports::<TestKey>(&state, &tasks, request);
    let next = pre_call_hook_ports::<TestKey>(&state, &tasks, RequestGuardrails::default());
    let mut body = data(r#"{"model":"route"}"#);
    ports.compression.arm(&mut body).await;
    assert_eq!(
        body,
        data(r#"{"model":"route","metadata":{"guardrails":["compact"]}}"#)
    );
    let context = ports.context.lock().unwrap().clone().unwrap();
    assert!(context.model_hop_armed);
    assert!(context.suppressed_guardrails.contains("blocking-guardrail"));
    assert_eq!(*next.context.lock().unwrap(), Ok(Context::default()));
    let caller = key(r#"{"api_key":"key-1"}"#);
    let passed = ports
        .hooks
        .pre_call_hook(&caller, body.clone(), RouteType::Completion, false)
        .await
        .unwrap();
    assert_eq!(passed, data(AFTER_PRE_CALL));
    next.hooks
        .pre_call_hook(&caller, body, RouteType::Completion, false)
        .await
        .unwrap_err();
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn ambiguous_admin_stops_before_guardrails() {
    let tasks = TaskTracker::new();
    let state = state_with_team_markers();
    let _hook = install_pre_call(&state.shared.proxy_logging);
    register(&state.shared.proxy_logging, Arc::new(BlockingGuardrail));
    let request = RequestGuardrails {
        active: Vec::new(),
        authority: Authority {
            team_id: None,
            proxy_admin: true,
        },
    };
    let ports = pre_call_hook_ports::<TestKey>(&state, &tasks, request);
    let caller = key(r#"{"api_key":"admin"}"#);
    let mut body = data(r#"{"model":"shared"}"#);
    ports.compression.arm(&mut body).await;
    let failure = ports
        .hooks
        .pre_call_hook(&caller, body, RouteType::Completion, false)
        .await
        .unwrap_err();
    let PreCallFailure::Proxy(error) = failure else {
        panic!("the blocking guardrail ran before the catalog error");
    };
    assert_eq!(error.code, "400");
    assert_eq!(error.openai_code.as_deref(), Some("400"));
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.param, None);
    assert_eq!(
        error.message,
        "Model name 'shared' matches deployments from multiple teams. Specify the deployment ID directly to disambiguate."
    );
    let mut retry = data(r#"{"model":"plain"}"#);
    ports.compression.arm(&mut retry).await;
    assert_eq!(*ports.context.lock().unwrap(), Ok(Context::default()));
    tasks.close();
    tasks.wait().await;
}

struct Source(Arc<AtomicBool>);
struct Guard;
impl GuardrailContract for Guard {}

impl Resync for Source {
    fn resync(&self, key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send {
        assert_eq!(key, "route");
        self.0.store(true, Ordering::Relaxed);
        ready(Ok(true))
    }
}

#[async_trait]
impl GuardrailLookup for Source {
    async fn initialized(&self, guardrail_name: &str) -> Option<Arc<GuardrailCallback>> {
        self.0
            .load(Ordering::Relaxed)
            .then(|| Arc::new(guardrail(guardrail_name)))
    }
}

#[tokio::test]
async fn routing_resync_finds_initialized_guardrail() {
    let present = Arc::new(AtomicBool::new(false));
    let source = Source(Arc::clone(&present));
    let read_through = RegistryReadThrough::new(Source(present));
    let lookup = RoutingLookup {
        lookup: &source,
        read_through: &read_through,
        resolve: &|callback| {
            assert_eq!(
                callback.base.settings.guardrail_name.as_deref(),
                Some("route")
            );
            Some(Arc::new(Guard))
        },
    };
    let found = lookup.initialized("route").await.unwrap();
    assert!(found.callback.is_compression());
}
