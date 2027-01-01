use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_types::ports::Moderation as _;
use betterlite_sdk::router_completion::RouterCompletionParts;
use rstest::rstest;
use serde_json::{Number, from_str};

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
    Arc::get_mut(&mut built.parts).unwrap().routing = Arc::new(routed(router, PinsTier(None)));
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

// a member marker's gate: it records the team of the caller the selection lent it and refuses a call with none
#[derive(Default)]
struct MemberGate(Mutex<Vec<Option<String>>>);

#[async_trait]
impl PreRoutingHook for MemberGate {
    async fn pre_route(
        &self,
        _call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        let team = context.caller.and_then(team_id).map(str::to_owned);
        let refused = team.is_none();
        self.0.lock().unwrap().push(team);
        if refused {
            let message = String::from("Member auto-routers require authenticated team access");
            let details = ResponseDetails::for_provider(message, None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        Ok(None)
    }
}

struct Gated(Arc<MemberGate>);

impl RouteServices for Gated {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(self.0.as_ref())
    }
}

fn gated_parts(gate: &Arc<MemberGate>) -> Arc<RouterCompletionParts> {
    let router = named_like_a_model();
    let mut built = completion(
        Arc::clone(&router),
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    );
    Arc::get_mut(&mut built.parts).unwrap().routing =
        Arc::new(routed(router, Gated(Arc::clone(gate))));
    built.parts
}

// authorize_member_auto_router_inference reads the actor off the kwargs' metadata, so a team member passes and an anonymous call is refused
#[rstest]
#[case::team_member(
    "metadata",
    r#"{"user_api_key_auth": {"token": "hashed-key", "team_id": "team-a"}}"#,
    Some("team-a")
)]
#[case::litellm_metadata_member(
    "litellm_metadata",
    r#"{"user_api_key_auth": {"token": "hashed-key", "team_id": "team-a"}}"#,
    Some("team-a")
)]
#[case::anonymous("metadata", "{}", None)]
#[case::not_an_object("metadata", r#"{"user_api_key_auth": "team-a"}"#, None)]
#[tokio::test]
async fn the_moderation_selection_lends_the_hook_the_metadata_caller(
    #[case] bucket: &str,
    #[case] metadata: &str,
    #[case] team: Option<&str>,
) {
    let gate = Arc::new(MemberGate::default());
    let router = named_like_a_model();
    let adapter = ModerationAdapter {
        source: Arc::new(router),
        parts: gated_parts(&gate),
    };
    let request = RequestMap::from([
        (String::from("model"), text("chat")),
        (String::from("input"), text("is this allowed?")),
        (String::from(bucket), from_str(metadata).unwrap()),
    ]);
    let selected = adapter.select("chat", &request).await;
    assert_eq!(*gate.0.lock().unwrap(), vec![team.map(str::to_owned)]);
    match team {
        Some(_) => {
            selected.unwrap();
        }
        None => {
            let error = selected.unwrap_err();
            assert_eq!(error.class().metadata().status_code, 403);
        }
    }
}
