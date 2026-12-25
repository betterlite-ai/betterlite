use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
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
