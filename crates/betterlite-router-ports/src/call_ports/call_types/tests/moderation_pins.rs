use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_types::ports::Moderation as _;
use serde_json::Number;

use super::super::ModerationAdapter;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::routed;
use crate::completion_ports::tests::support::{
    PinsTier, Target, Walks, completion, named_like_a_model, text,
};
use crate::router_source::RouterSource;

// _pass_through_moderation_endpoint_factory lends kwargs to async_get_available_deployment, so the hook's pins reach the call
#[tokio::test]
async fn the_hooks_pins_reach_the_moderation_call() {
    let router = named_like_a_model();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut built = completion(
        Arc::clone(&router),
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    );
    Arc::get_mut(&mut built.parts).unwrap().routing = Arc::new(routed(router, PinsTier));
    let adapter = ModerationAdapter {
        source,
        parts: built.parts,
    };
    // record_pre_routing_selection stamps only a metadata bucket the caller sent
    let mut request = RequestMap::from([
        (String::from("model"), text("chat")),
        (String::from("input"), text("is this allowed?")),
        (String::from("metadata"), Json::Object(JsonObject::new())),
        (
            String::from("max_completion_tokens"),
            Json::Number(Number::from(900_u16)),
        ),
    ]);
    let deployment = adapter.select("chat", &request).await.unwrap();
    adapter.update(&deployment, &mut request).unwrap();
    assert_eq!(
        request.get("max_tokens"),
        Some(&Json::Number(Number::from(64_u8)))
    );
    assert_eq!(request.get("max_completion_tokens"), None);
    assert_eq!(request.get("max_output_tokens"), None);
    assert_eq!(request.get("input"), Some(&text("is this allowed?")));
    let Some(Json::Object(metadata)) = request.get("metadata") else {
        panic!("the selection must stamp the request's metadata");
    };
    assert_eq!(
        metadata.get("pre_routing_selected_model"),
        Some(&text("openai/gpt-4o"))
    );
    let Some(Json::Object(info)) = request.get("model_info") else {
        panic!("the update must copy the selected deployment's model info");
    };
    assert_eq!(info.get("id"), Some(&text("dep-z")));
    assert!(!info.contains_key("_pre_routing_request_writes"));
}
