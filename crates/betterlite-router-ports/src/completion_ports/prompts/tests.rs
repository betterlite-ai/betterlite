#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::prompt_dispatch::ports::{
    CompilePromptCall, CompiledPrompt, PromptPorts as _,
};
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::ports::{FallbackRuns, PromptManagement as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AttemptScope, PromptCalls, RouterError,
};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use super::{AdapterPorts, PromptCompiler, PromptsAdapter, UnmanagedPrompts};
use crate::completion_ports::routing::RoutingAdapter;
use crate::completion_ports::tests::routed;
use crate::completion_ports::tests::support::{
    Cooldowns, Target, Walks, chat_request, clients_over, completion, entry, lock, parts,
    routing_config, text, two_deployments,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// A prompt backend that renames the model, so a case picks the leg the factory ends in.
struct Renamed(&'static str);

#[async_trait]
impl PromptCompiler for Renamed {
    async fn compile(&self, call: CompilePromptCall<'_>) -> Result<CompiledPrompt, RouterError> {
        Ok(CompiledPrompt {
            model: self.0.to_owned(),
            messages: call.messages.to_vec(),
            optional_params: JsonObject::new(),
        })
    }
}

#[tokio::test]
async fn unmanaged_returns_inputs() {
    let messages = vec![text("hi")];
    let params = JsonObject::from([(
        String::from("temperature"),
        Json::Number(Number::from(1_u8)),
    )]);
    let request = JsonObject::new();
    let prompt_id = text("greeting");
    let compiled = UnmanagedPrompts
        .compile(CompilePromptCall {
            model: "openai/gpt-4o",
            messages: &messages,
            non_default_params: &params,
            prompt_id: Some(&prompt_id),
            prompt_variables: None,
            prompt_label: None,
            request: &request,
            injected_for_every_deployment: true,
        })
        .await
        .unwrap();
    let expected = CompiledPrompt {
        model: String::from("openai/gpt-4o"),
        messages,
        optional_params: params,
    };
    assert_eq!(compiled, expected);
}

#[rstest]
#[case::direct("openai/gpt-4o-direct", 1, 0, "answered")]
#[case::routed("chat", 0, 1, "walked")]
#[tokio::test]
async fn factory_reaches_prompt_calls(
    #[case] compiled: &'static str,
    #[case] direct_calls: usize,
    #[case] walks: usize,
    #[case] answer: &str,
) {
    let target = Arc::new(Target::default());
    let walked = Arc::new(Walks::default());
    let walk: Arc<dyn FallbackRuns> = Arc::<Walks>::clone(&walked);
    let compiler = Arc::new(Renamed(compiled));
    let router = completion(two_deployments(), Arc::clone(&target), walk, compiler);
    let mut request = chat_request("chat");
    request.insert(String::from("prompt_id"), text("greeting"));
    request.insert(String::from("original_function"), text("_acompletion"));
    let scope = AttemptScope::default();
    let calls = PromptCalls(&router, &scope);
    let reply = router.parts.prompts.factory(calls, request).await.unwrap();
    let sent = lock(&target.seen).clone();
    assert_eq!(sent.len(), direct_calls);
    assert!(
        sent.iter()
            .all(|call| !call.contains_key("original_function"))
    );
    assert!(
        sent.iter()
            .all(|call| call.get("model") == Some(&text(compiled)))
    );
    let hops = lock(&walked.0).clone();
    assert_eq!(hops.len(), walks);
    assert!(
        hops.iter()
            .all(|call| call.get("model") == Some(&text(compiled)))
    );
    let kept = text("_acompletion");
    assert!(
        hops.iter()
            .all(|call| call.get("original_function") == Some(&kept))
    );
    let AsyncAnswer::Response(body) = reply else {
        panic!("both legs answer with a response");
    };
    assert_eq!(*body, text(answer));
}

#[tokio::test]
async fn prompt_call_keeps_deployment() {
    let target = Arc::new(Target::default());
    let router = completion(
        named_like_a_model(),
        Arc::clone(&target),
        Arc::new(Walks::default()),
        Arc::new(Renamed("openai/direct")),
    );
    let mut request = chat_request("chat");
    request.insert(String::from("prompt_id"), text("greeting"));
    let scope = AttemptScope::default();
    let calls = PromptCalls(&router, &scope);
    router.parts.prompts.factory(calls, request).await.unwrap();
    let sent = lock(&target.seen).clone();
    let [call] = sent.as_slice() else {
        panic!("the compiled prompt should reach the direct target once");
    };
    let Some(Json::Object(info)) = call.get("model_info") else {
        panic!("the compiled request must carry the selected deployment's model info");
    };
    assert_eq!(info.get("id"), Some(&text("dep-a")));
    let Some(Json::Object(metadata)) = call.get("metadata") else {
        panic!("the selected deployment must be recorded before compilation");
    };
    assert_eq!(metadata.get("deployment"), Some(&text("openai/gpt-4o")));
    assert_eq!(metadata.get("deployment_model_name"), Some(&text("chat")));
    assert_eq!(call.get("model"), Some(&text("openai/direct")));
}

// a router whose pre-routing hook sends every call to the provider-named group with a pinned output ceiling
struct PinsTier;

#[async_trait]
impl PreRoutingHook for PinsTier {
    async fn pre_route(
        &self,
        _call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
        _context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        Ok(Some(PreRoutingResponse {
            model: String::from("openai/gpt-4o"),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: Some(JsonObject::from([(
                String::from("max_tokens"),
                Json::Number(Number::from(64_u8)),
            )])),
        }))
    }
}

impl RouteServices for PinsTier {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(self)
    }
}

// _prompt_management_factory lends kwargs to async_get_available_deployment, so the hook's pins reach the sent call
#[tokio::test]
async fn the_hooks_pins_reach_the_prompt_call() {
    let target = Arc::new(Target::default());
    let router = completion(
        named_like_a_model(),
        Arc::clone(&target),
        Arc::new(Walks::default()),
        Arc::new(Renamed("openai/direct")),
    );
    let mut prompts = prompts_over(named_like_a_model());
    prompts.routing = Arc::new(routed(named_like_a_model(), PinsTier));
    prompts.compiler = Arc::new(Renamed("openai/direct"));
    let mut request = chat_request("chat");
    request.insert(String::from("prompt_id"), text("greeting"));
    // record_pre_routing_selection stamps only a metadata bucket the caller sent
    request.insert(String::from("metadata"), Json::Object(JsonObject::new()));
    request.insert(
        String::from("max_completion_tokens"),
        Json::Number(Number::from(900_u16)),
    );
    let scope = AttemptScope::default();
    prompts
        .factory(PromptCalls(&router, &scope), request)
        .await
        .unwrap();
    let sent = lock(&target.seen).clone();
    let [call] = sent.as_slice() else {
        panic!("the compiled prompt should reach the direct target once");
    };
    assert_eq!(
        call.get("max_tokens"),
        Some(&Json::Number(Number::from(64_u8)))
    );
    assert_eq!(call.get("max_completion_tokens"), None);
    let Some(Json::Object(info)) = call.get("model_info") else {
        panic!("the compiled request must carry the selected deployment's model info");
    };
    assert_eq!(info.get("id"), Some(&text("dep-z")));
    let Some(Json::Object(metadata)) = call.get("metadata") else {
        panic!("the selection must stamp the request's metadata");
    };
    assert_eq!(
        metadata.get("pre_routing_selected_model"),
        Some(&text("openai/gpt-4o"))
    );
}

#[tokio::test]
async fn plain_groups_are_unmanaged() {
    let router = unmanaged(two_deployments());
    assert!(!router.parts.prompts.is_prompt_management_model("chat"));
    assert!(!router.parts.prompts.is_prompt_management_model("missing"));
}

// a RouterCompletion whose prompt backend leaves every prompt as it came
fn unmanaged(router: Arc<ProxyRouter>) -> RouterCompletion {
    completion(
        router,
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    )
}

fn prompts_over(router: Arc<ProxyRouter>) -> PromptsAdapter {
    let source: Arc<dyn RouterSource> = Arc::new(router);
    PromptsAdapter {
        source: Arc::clone(&source),
        routing: Arc::new(RoutingAdapter {
            source: Arc::clone(&source),
            config: Arc::new(routing_config(Vec::new(), Arc::new(Cooldowns::default()))),
        }),
        clients: Arc::new(clients_over(Arc::clone(&source), None)),
        compiler: Arc::new(UnmanagedPrompts),
    }
}

// a group named like a provider model, next to the chat deployment whose litellm model it is
fn named_like_a_model() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("openai/gpt-4o", "dep-z", "openai/gpt-4.1-mini"),
        entry("chat", "dep-a", "openai/gpt-4o"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

// _prompt_management_factory: specific_deployment is bool | None, and True picks the deployment by its litellm model
#[rstest]
#[case::absent(None, Some("dep-z"))]
#[case::null(Some(Json::Null), Some("dep-z"))]
#[case::off(Some(Json::Bool(false)), Some("dep-z"))]
#[case::on(Some(Json::Bool(true)), Some("dep-a"))]
#[case::text(Some(text("yes")), None)]
#[tokio::test]
async fn specific_deployment_is_a_boolean(
    #[case] specific: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let router = named_like_a_model();
    let adapter = prompts_over(Arc::clone(&router));
    let gateway = unmanaged(Arc::clone(&router));
    let scope = AttemptScope::default();
    let ports = AdapterPorts {
        adapter: &adapter,
        router,
        calls: PromptCalls(&gateway, &scope),
    };
    let messages = vec![text("hi")];
    let picked = ports
        .select_deployment(
            "openai/gpt-4o",
            &messages,
            specific.as_ref(),
            &mut JsonObject::new(),
        )
        .await;
    match (picked, expected) {
        (Ok(deployment), Some(id)) => assert_eq!(deployment.id(), Some(id)),
        (Err(error), None) => {
            assert_eq!(error.to_string(), "specific_deployment must be a boolean");
            assert_eq!(error.class.metadata().status_code, 400);
        }
        (Ok(_), None) | (Err(_), Some(_)) => panic!("the pick does not match the case"),
    }
}

// _is_prompt_management_model reads get_model_list, which follows model_group_alias to the group
#[tokio::test]
async fn aliases_reach_prompt_deployments() {
    let mut settings = parts(vec![entry("prompts", "dep-p", "langfuse/greeting")]);
    let alias = GroupAlias {
        model: String::from("prompts"),
        hidden: false,
    };
    settings.model_group_alias = IndexMap::from([(String::from("pm"), alias)]);
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let adapter = prompts_over(Arc::clone(&router));
    assert!(adapter.is_prompt_management_model("pm"));
    assert!(adapter.is_prompt_management_model("prompts"));
    assert!(!adapter.is_prompt_management_model("missing"));
    let gateway = unmanaged(Arc::clone(&router));
    let scope = AttemptScope::default();
    let ports = AdapterPorts {
        adapter: &adapter,
        router,
        calls: PromptCalls(&gateway, &scope),
    };
    assert!(ports.has_deployments("pm"));
    assert!(!ports.has_deployments("missing"));
}

// the factory's own deployment pick keeps the router's 400 for a model with no deployments
#[tokio::test]
async fn factory_keeps_the_routing_class() {
    let router = unmanaged(two_deployments());
    let mut request = chat_request("missing");
    request.insert(String::from("prompt_id"), text("greeting"));
    let scope = AttemptScope::default();
    let calls = PromptCalls(&router, &scope);
    let Err(error) = router.parts.prompts.factory(calls, request).await else {
        panic!("a model without deployments has nothing to compile against");
    };
    assert_eq!(error.class.metadata().status_code, 400);
    assert_eq!(
        error.to_string(),
        "You passed in model=missing. There are no healthy deployments for this model"
    );
}
