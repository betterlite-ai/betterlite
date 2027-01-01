use std::future::pending;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use serde_json::from_str;

use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::{CompactionArm, HookPorts};
use crate::automatic_router_pipeline::{HookCall, PreRouting};
use crate::cache_cost_routing::PreRoutingResponse;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::pre_routing_registry::Request;
use crate::pre_routing_registry::bindings::Bindings;
use crate::pre_routing_registry::support::{Offline, load};
use crate::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use crate::router_predicates::JsonMap;
use crate::routing_value_store::{RoutingValueStore, StoreSettings};
use crate::semantic_router::service::AutoRouter;
use crate::strategy_registration::complexity::ComplexityStrategy;

pub(super) const ROUTES: &str = include_str!("../fixtures/routes.json");
pub(super) const SYSTEM: &str = r#"[{"role": "system", "content": "answer briefly"}]"#;
pub(super) const USER: &str = r#"[{"role": "user", "content": "write a long essay on rivers"}]"#;

// every port call in order, so a test sees which steps ran and on which name
#[derive(Default)]
pub(super) struct Ports {
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) denied: Option<ErrorClass>,
    pub(super) compressed: Option<Vec<Message>>,
    pub(super) stalled: bool,
}

// the model and messages each arm call saw
type ArmCall = (Option<String>, Option<Vec<Message>>);

#[derive(Default)]
pub(super) struct Arm {
    pub(super) calls: Mutex<Vec<ArmCall>>,
    pub(super) refused: Option<ErrorClass>,
}

use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct Case {
    pub(super) decisions: AtomicUsize,
    pub(super) model: &'static str,
    pub(super) kwargs: JsonMap,
    pub(super) messages: Option<Vec<Message>>,
    pub(super) tags: Vec<String>,
}

pub(super) fn case(model: &'static str, messages: Option<&str>) -> Case {
    Case {
        decisions: AtomicUsize::new(0),
        model,
        kwargs: JsonMap::new(),
        messages: messages.map(|text| from_str(text).unwrap()),
        tags: Vec::new(),
    }
}

pub(super) fn denied(message: &str) -> ErrorClass {
    let details = ResponseDetails::for_provider(message.to_owned(), None, "litellm");
    ErrorClass::PermissionDenied(Box::new(details))
}

pub(super) fn stamped<'kwargs>(kwargs: &'kwargs JsonMap, key: &str) -> Option<&'kwargs Json> {
    let Some(Json::Object(fields)) = kwargs.get("metadata") else {
        return None;
    };
    fields.get(key)
}

fn reply(model: &str, messages: Option<&[Message]>) -> PreRoutingResponse {
    PreRoutingResponse {
        model: model.to_owned(),
        messages: messages.map(<[Message]>::to_vec),
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params: None,
    }
}

pub(super) async fn run(
    ports: &Ports,
    arm: Option<&dyn CompactionArm>,
    case: &mut Case,
) -> Result<Option<PreRoutingResponse>, HookError> {
    let snapshot = load(ROUTES).unwrap();
    let settings = StoreSettings {
        max_size_in_memory: Some(16),
        default_ttl_seconds: None,
        max_size_per_item: None,
        loaded_max_size_per_item_kib: 1024,
    };
    let store = RoutingValueStore::new(settings, Arc::new(|| 0.0_f64)).unwrap();
    let bindings = Bindings::Local(&store);
    let mut request = Request::default();
    request.tags.clone_from(&case.tags);
    let observe = || {
        case.decisions.fetch_add(1, Ordering::Relaxed);
    };
    let hook = PreRouting {
        on_decision: Some(&observe),
        snapshot: &snapshot,
        bindings: &bindings,
        ports,
        global_redaction: false,
    };
    let call = HookCall {
        model: case.model,
        request_kwargs: &mut case.kwargs,
        messages: case.messages.as_deref(),
        input: None,
        specific_deployment: false,
        request: &request,
    };
    // every case runs through the selection's seam, so the trait answers exactly what the service decides
    PreRoutingHook::pre_route(&hook, call, arm, CallContext::default()).await
}

impl Ports {
    fn logged<Answer>(&self, line: String, answer: Answer) -> Answer {
        self.calls.lock().unwrap().push(line);
        answer
    }
}

#[async_trait]
impl HookPorts<Offline> for Ports {
    async fn run_plugins(&self, model: &str, _call: &mut HookCall<'_>) -> Result<(), ErrorClass> {
        self.logged(format!("plugins {model}"), Ok(()))
    }

    async fn authorize(
        &self,
        marker: Option<&DeploymentSpec>,
        _request_kwargs: &JsonMap,
    ) -> Result<(), ErrorClass> {
        let id = marker.and_then(DeploymentSpec::id).unwrap_or_default();
        let answer = self.logged(format!("authorize {id}"), self.denied.clone());
        if self.stalled {
            pending::<()>().await;
        }
        answer.map_or(Ok(()), Err)
    }

    async fn routing_messages(
        &self,
        model: &str,
        _call: &HookCall<'_>,
    ) -> Result<Option<Vec<Message>>, ErrorClass> {
        self.logged(format!("routing {model}"), Ok(self.compressed.clone()))
    }

    async fn semantic(
        &self,
        _router: &AutoRouter<Offline>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        let answer = reply("code", call.messages);
        self.logged(format!("semantic {}", call.model), Ok(Some(answer)))
    }

    async fn complexity(
        &self,
        strategy: &ComplexityStrategy,
        _marker: Option<&DeploymentSpec>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        let line = format!("complexity {} {}", strategy.model_name, call.model);
        self.logged(line, Ok(Some(reply("small", None))))
    }
}

#[async_trait]
impl CompactionArm for Arm {
    async fn arm(
        &self,
        model: Option<&str>,
        messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass> {
        let call = (model.map(str::to_owned), messages.map(<[Message]>::to_vec));
        self.calls.lock().unwrap().push(call);
        self.refused.clone().map_or(Ok(()), Err)
    }
}
