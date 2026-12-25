use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::response_id_codecs::encrypted::wrap_encrypted_content;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::responses_affinity::config::AffinitySettings;
use betterlite_router::responses_affinity::history::typed_messages;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use serde_json::Number;

use super::routes::plain_config;
use super::support::{Services, chat_request, text, with_backup};
use crate::completion_ports::routing::RoutingAdapter;

// a pre-routing strategy that sends every call to the backup group
struct ToBackup;

#[async_trait]
impl PreRoutingHook for ToBackup {
    async fn pre_route(
        &self,
        _call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        Ok(Some(PreRoutingResponse {
            model: "backup".to_owned(),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: None,
        }))
    }
}

// a router that registered the backup strategy
struct Hooked(ToBackup);

impl RouteServices for Hooked {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(&self.0)
    }
}

// the chat group's pick under the given services, with the selection's writes applied to the request it lent
async fn pick_chat(services: Arc<dyn RouteServices>, request: &mut RequestMap) -> Deployment {
    let mut config = plain_config();
    config.services = services;
    let adapter = RoutingAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(config),
    };
    let mut messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, request, None, None);
    let picked = adapter.select_editing(&selection).await.unwrap();
    picked.apply(request, &mut messages)
}

// The hook runs before the group is resolved, so the pick comes from the group it chose, and its stamp reaches the request
#[tokio::test]
async fn pre_routing_routes_the_hooks_group_and_stamps_the_request() {
    let mut request = chat_request("chat");
    let bucket = Json::Object(JsonObject::new());
    request.insert("litellm_metadata".to_owned(), bucket);
    let deployment = pick_chat(Arc::new(Hooked(ToBackup)), &mut request).await;
    assert_eq!(deployment.model_info.get("id"), Some(&text("dep-c")));
    let stamped = JsonObject::from([("pre_routing_selected_model".to_owned(), text("backup"))]);
    assert_eq!(
        request.get("litellm_metadata"),
        Some(&Json::Object(stamped))
    );
}

// With no strategy registered the selection still hands the caller's own ceiling back, and the carrier it pops leaves the request
#[tokio::test]
async fn pre_routing_restores_the_callers_ceiling_without_a_hook() {
    let mut request = chat_request("chat");
    let ceiling = JsonObject::from([(
        "max_tokens".to_owned(),
        Json::Number(Number::from(1000_u64)),
    )]);
    let metadata = JsonObject::from([("_client_output_ceiling".to_owned(), Json::Object(ceiling))]);
    request.insert("max_tokens".to_owned(), Json::Number(Number::from(64_u64)));
    request.insert(
        "max_output_tokens".to_owned(),
        Json::Number(Number::from(64_u64)),
    );
    request.insert("metadata".to_owned(), Json::Object(metadata));
    let deployment = pick_chat(Arc::new(Services), &mut request).await;
    let pool = [Some(text("dep-a")), Some(text("dep-b"))];
    assert!(pool.contains(&deployment.model_info.get("id").cloned()));
    assert_eq!(
        request.get("max_tokens"),
        Some(&Json::Number(Number::from(1000_u64)))
    );
    assert_eq!(request.get("max_output_tokens"), None);
}

// a strategy that keeps the chat group and routes on a list of its own, or hands back the messages it was lent when it holds none
struct Handing(Option<Vec<Message>>);

#[async_trait]
impl PreRoutingHook for Handing {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let lent = call.messages.map(<[Message]>::to_vec);
        Ok(Some(PreRoutingResponse {
            model: "chat".to_owned(),
            messages: self.0.clone().or(lent),
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: None,
        }))
    }
}

// a router that registered the strategy and EncryptedContentAffinityCheck with its global default
struct HookedAffinity(Handing, AffinitySettings);

impl RouteServices for HookedAffinity {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(&self.0)
    }

    fn responses_affinity(&self) -> Option<&AffinitySettings> {
        Some(&self.1)
    }
}

fn text_block(value: &str) -> Json {
    Json::Object(JsonObject::from([
        ("type".to_owned(), text("text")),
        ("text".to_owned(), text(value)),
    ]))
}

// a thinking block an origin outside the pool minted, which the check strips before the pick
fn foreign_thinking() -> Json {
    let wrapped = wrap_encrypted_content("cipher", "dep-gone");
    let signature = format!("litellm_encrypted_reasoning:{wrapped}");
    Json::Object(JsonObject::from([
        ("type".to_owned(), text("thinking")),
        ("thinking".to_owned(), text("t")),
        ("signature".to_owned(), text(&signature)),
    ]))
}

fn assistant_turns(blocks: Vec<Json>) -> Json {
    let turn = JsonObject::from([
        ("role".to_owned(), text("assistant")),
        ("content".to_owned(), Json::List(blocks)),
    ]);
    Json::List(vec![Json::Object(turn)])
}

// The strategy hands back the messages it was lent, so the block the check strips from them leaves the call's own messages too
#[tokio::test]
async fn pre_routing_strips_the_messages_the_hook_hands_back_from_the_call() {
    let mut request = chat_request("chat");
    let sent = assistant_turns(vec![foreign_thinking(), text_block("keep")]);
    request.insert("messages".to_owned(), sent);
    let services = HookedAffinity(Handing(None), AffinitySettings::default());
    let deployment = pick_chat(Arc::new(services), &mut request).await;
    let pool = [Some(text("dep-a")), Some(text("dep-b"))];
    assert!(pool.contains(&deployment.model_info.get("id").cloned()));
    let stripped = assistant_turns(vec![text_block("keep")]);
    assert_eq!(request.get("messages"), Some(&stripped));
}

// The strategy routes on a list of its own, which the check strips for the pick only, so the call keeps the messages it sent
#[tokio::test]
async fn pre_routing_keeps_the_calls_messages_over_the_hooks_own_list() {
    let mut request = chat_request("chat");
    let sent = request.get("messages").cloned();
    let routing = assistant_turns(vec![foreign_thinking(), text_block("summary")]);
    let services = HookedAffinity(
        Handing(typed_messages(Some(&routing))),
        AffinitySettings::default(),
    );
    let deployment = pick_chat(Arc::new(services), &mut request).await;
    let pool = [Some(text("dep-a")), Some(text("dep-b"))];
    assert!(pool.contains(&deployment.model_info.get("id").cloned()));
    assert_eq!(request.get("messages").cloned(), sent);
}
