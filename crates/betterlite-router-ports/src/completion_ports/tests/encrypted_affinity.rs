use std::sync::Arc;

use betterlite_core::api::response_id_codecs::encrypted::{
    build_encrypted_item_id, wrap_encrypted_content,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::responses_affinity::config::{AffinitySettings, ENABLED_FLAG};
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::picked::Picked;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;

use super::routes::plain_config;
use super::support::{text, two_deployments};
use crate::completion_ports::routing::RoutingAdapter;

const PINNED: &str = "_encrypted_content_affinity_pinned";

// A router that registered EncryptedContentAffinityCheck with its global default, so every group's follow-ups are read.
struct Registered(AffinitySettings);

impl RouteServices for Registered {
    fn responses_affinity(&self) -> Option<&AffinitySettings> {
        Some(&self.0)
    }
}

fn object(entries: &[(&str, Json)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn user_turn() -> Json {
    Json::Object(object(&[("role", text("user")), ("content", text("next"))]))
}

// A Responses follow-up: the reasoning item the origin minted ahead of a user turn, with a litellm_metadata dict.
fn follow_up(origin: &str) -> RequestMap {
    let reasoning = object(&[
        ("type", text("reasoning")),
        ("id", text(&build_encrypted_item_id(origin, "r1"))),
        (
            "encrypted_content",
            text(&wrap_encrypted_content("cipher", origin)),
        ),
    ]);
    object(&[
        ("model", text("chat")),
        (
            "input",
            Json::List(vec![Json::Object(reasoning), user_turn()]),
        ),
        ("litellm_metadata", Json::Object(JsonObject::new())),
    ])
}

fn registered() -> RoutingAdapter {
    let mut config = plain_config();
    config.services = Arc::new(Registered(AffinitySettings::default()));
    RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    }
}

async fn pick(request: &RequestMap, messages: &Json) -> Picked {
    let selection = Selection("chat", messages, None, request, None, None);
    registered().select_editing(&selection).await.unwrap()
}

fn flagged() -> Json {
    Json::Object(object(&[(ENABLED_FLAG, Json::Bool(true))]))
}

// The origin is in the pool, so the pick is its deployment and the request keeps its input with both flags written in.
#[tokio::test]
async fn encrypted_affinity_pins_the_origin_and_writes_the_flags_back() {
    let mut request = follow_up("dep-b");
    let sent = request.get("input").cloned();
    let picked = pick(&request, &Json::Null).await;
    let mut messages = Json::Null;
    let deployment = picked.apply(&mut request, &mut messages);
    assert_eq!(deployment.model_info.get("id"), Some(&text("dep-b")));
    assert_eq!(request.get(PINNED), Some(&Json::Bool(true)));
    assert_eq!(request.get("litellm_metadata"), Some(&flagged()));
    assert_eq!(request.get("input").cloned(), sent);
    assert_eq!(messages, Json::Null);
}

// No deployment carries the origin, so its cipher-only reasoning leaves the input the request map replays, and no pin is written.
#[tokio::test]
async fn encrypted_affinity_writes_the_stripped_input_back() {
    let mut request = follow_up("dep-gone");
    let picked = pick(&request, &Json::Null).await;
    let mut messages = Json::Null;
    let deployment = picked.apply(&mut request, &mut messages);
    let pool = [Some(text("dep-a")), Some(text("dep-b"))];
    assert!(pool.contains(&deployment.model_info.get("id").cloned()));
    assert_eq!(request.get("input"), Some(&Json::List(vec![user_turn()])));
    assert_eq!(request.get("litellm_metadata"), Some(&flagged()));
    assert_eq!(request.get(PINNED), None);
}

// An embedding input in the messages slot is no message list, so the check reads it as absent and still pins the origin.
#[tokio::test]
async fn encrypted_affinity_reads_a_messages_value_that_does_not_parse_as_absent() {
    let mut request = follow_up("dep-b");
    let mut messages = text("embed me");
    let picked = pick(&request, &messages).await;
    let deployment = picked.apply(&mut request, &mut messages);
    assert_eq!(deployment.model_info.get("id"), Some(&text("dep-b")));
    assert_eq!(request.get(PINNED), Some(&Json::Bool(true)));
    assert_eq!(messages, text("embed me"));
}

// get_available_deployment never runs the callback filters, so a litellm_metadata the check cannot assign into fails only the async pick.
#[tokio::test]
async fn encrypted_affinity_leaves_the_sync_selection_alone() {
    let mut request = follow_up("dep-b");
    request.insert("litellm_metadata".to_owned(), text("tags"));
    let routing = registered();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    assert!(routing.select_editing(&selection).await.is_err());
    let deployment = routing.select_sync(&selection).await.unwrap();
    let pool = [Some(text("dep-a")), Some(text("dep-b"))];
    assert!(pool.contains(&deployment.model_info.get("id").cloned()));
}
