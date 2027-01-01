use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_sdk::router_generic::RouterGeneric;
use rstest::rstest;
use serde_json::{Number, from_str};

use super::{Fake, Owners, call_types, services, table};
use crate::completion_ports::routing::RoutingAdapter;
use crate::completion_ports::tests::compaction_calls::{Chars, Window};
use crate::completion_ports::tests::routed;
use crate::completion_ports::tests::support::{fallbacks_adapter, named_like_a_model, text};
use crate::router_source::RouterSource;

#[derive(Default)]
struct MemberGate(Mutex<Vec<Option<String>>>);

#[async_trait]
impl PreRoutingHook for MemberGate {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        _arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        if call.model != "chat" {
            return Ok(None);
        }
        let team = context.caller.and_then(team_id);
        self.0.lock().unwrap().push(team.map(str::to_owned));
        if team != Some("team-a") {
            let message = String::from("Member auto-routers require authenticated team access");
            let details = ResponseDetails::for_provider(message, None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        // The text is available to semantic routing, but the explicit input argument would switch the ceiling to Responses.
        assert!(call.input.is_none());
        if !matches!(call.request_kwargs.get("input"), Some(Json::Text(body)) if body.starts_with("is this allowed?"))
        {
            return Ok(None);
        }
        Ok(Some(PreRoutingResponse {
            model: String::from("openai/gpt-4o"),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: Some(from_str(r#"{"max_tokens":64}"#).unwrap()),
        }))
    }
}

struct Gated(Arc<MemberGate>);

impl RouteServices for Gated {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(self.0.as_ref())
    }
}

fn gated_table(gate: &Arc<MemberGate>) -> (Arc<RouterCallTypes>, Arc<RoutingAdapter>) {
    let router = named_like_a_model();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(Arc::clone(&router), &source);
    let services_with_gate = Gated(Arc::clone(gate));
    let mut adapter = routed(Arc::clone(&router), services_with_gate);
    let config = Arc::get_mut(&mut adapter.config).unwrap();
    config.enable_pre_call_checks = true;
    config.limits = Arc::new(Window);
    config.tokens = Arc::new(Chars::default());
    let routing = Arc::new(adapter);
    Arc::get_mut(&mut ports.completion.parts).unwrap().routing =
        Arc::<RoutingAdapter>::clone(&routing);
    let generic = Arc::new(RouterGeneric::new(ports.clone(), Vec::new()).unwrap());
    let owners = Owners {
        fallbacks: fallbacks_adapter(router).config,
        assistants: Arc::new(Fake),
        embeddings: Arc::new(Fake),
    };
    let routes = call_types(
        source,
        generic,
        &ports,
        vec![(String::from("moderation"), Arc::new(Fake))],
        owners,
    )
    .unwrap();
    (routes, routing)
}

#[tokio::test]
async fn moderation_text_matches_a_tier_even_when_it_exceeds_the_input_window() {
    let gate = Arc::new(MemberGate::default());
    let (routes, routing) = gated_table(&gate);
    let actor = AuthInput::Dict(from_str(r#"{"token":"hashed-key","team_id":"team-a"}"#).unwrap());
    let caller = UserAPIKeyAuth::construct(actor).unwrap();
    // Chars counts each character as a token and Window admits at most 100.
    let input = Json::Text(format!("is this allowed? {}", "x".repeat(100)));
    let args = RequestMap::from([
        (String::from("model"), text("chat")),
        (String::from("input"), input.clone()),
    ]);
    let explicit = Selection(
        "openai/gpt-4o",
        &Json::Null,
        None,
        &args,
        Some(&caller),
        None,
    );
    let error = routing.select(&explicit).await.unwrap_err();
    assert!(matches!(error.class, ErrorClass::ContextWindowExceeded(_)));

    let answer = routes
        .call_with(GenericRequest {
            call_type: String::from("moderation"),
            args,
            caller: Some(Arc::new(caller)),
            logging: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(sent)) = answer else {
        panic!("expected moderation provider arguments")
    };
    assert_eq!(sent["input"], input);
    assert_eq!(sent["model"], text("openai/gpt-4.1-mini"));
    assert_eq!(sent["max_tokens"], Json::Number(Number::from(64_u8)));
}

#[tokio::test]
async fn moderation_without_a_hook_restores_the_original_ceiling() {
    let args = from_str(r#"{"model":"chat","input":"hello","max_tokens":12,"metadata":{"_client_output_ceiling":{"max_completion_tokens":80}}}"#).unwrap();
    let answer = table().call("moderation", args).await.unwrap();
    let GenericOutcome::Json(Json::Object(sent)) = answer else {
        panic!("expected provider arguments")
    };
    assert_eq!(
        sent["max_completion_tokens"],
        Json::Number(Number::from(80_u8))
    );
    assert!(!sent.contains_key("max_tokens"));
    let Json::Object(info) = &sent["model_info"] else {
        panic!("missing deployment")
    };
    assert!(!info.contains_key("_pre_routing_request_writes"));
}

#[rstest]
#[case::authenticated(Some("team-a"), "metadata", "{}")]
#[case::conflict(
    Some("team-a"),
    "litellm_metadata",
    r#"{"user_api_key_auth":{"team_id":"other"}}"#
)]
#[case::wrong_team(
    Some("other"),
    "metadata",
    r#"{"user_api_key_auth":{"team_id":"team-a"}}"#
)]
#[case::anonymous(None, "metadata", "{}")]
#[case::spoofed(
    None,
    "litellm_metadata",
    r#"{"user_api_key_auth":{"team_id":"team-a"}}"#
)]
#[tokio::test]
async fn moderation_routes_by_text_and_authenticated_caller(
    #[case] team: Option<&str>,
    #[case] bucket: &str,
    #[case] metadata: &str,
) {
    let gate = Arc::new(MemberGate::default());
    let (routes, _) = gated_table(&gate);
    let caller = team.map(|name| {
        let actor = format!(r#"{{"token":"hashed-key","team_id":"{name}"}}"#);
        Arc::new(UserAPIKeyAuth::construct(AuthInput::Dict(from_str(&actor).unwrap())).unwrap())
    });
    let args = RequestMap::from([
        (String::from("model"), text("chat")),
        (String::from("input"), text("is this allowed?")),
        (String::from(bucket), from_str(metadata).unwrap()),
        (
            String::from("max_completion_tokens"),
            Json::Number(Number::from(900_u16)),
        ),
    ]);
    let result = routes
        .call_with(GenericRequest {
            call_type: String::from("moderation"),
            caller,
            args,
            logging: None,
        })
        .await;
    assert_eq!(*gate.0.lock().unwrap(), vec![team.map(str::to_owned)]);
    if team != Some("team-a") {
        let Err(error) = result else {
            panic!("only an authenticated member may call the tier")
        };
        assert_eq!(error.class().metadata().status_code, 403);
        return;
    }
    let GenericOutcome::Json(Json::Object(sent)) = result.unwrap() else {
        panic!("expected the moderation arguments")
    };
    assert_eq!(sent["input"], text("is this allowed?"));
    assert_eq!(sent["model"], text("openai/gpt-4.1-mini"));
    assert_eq!(sent["max_tokens"], Json::Number(Number::from(64_u8)));
    assert!(!sent.contains_key("max_completion_tokens"));
    assert!(!sent.contains_key("max_output_tokens"));
    let Json::Object(stamped) = &sent[bucket] else {
        panic!("missing metadata")
    };
    assert_eq!(stamped["pre_routing_selected_model"], text("openai/gpt-4o"));
    let Json::Object(info) = &sent["model_info"] else {
        panic!("missing deployment")
    };
    assert_eq!(info["id"], text("dep-z"));
    assert!(!info.contains_key("_pre_routing_request_writes"));
}
