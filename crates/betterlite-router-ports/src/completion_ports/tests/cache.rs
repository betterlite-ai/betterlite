use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_context::local_ttl_cache::dual::{DualLocalCache, Ttl};
use betterlite_models::decisions::Json;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility as _,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter, TokenLimits};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_tokenizer::count::request::Message;
use rstest::rstest;

use super::compaction_calls::Chars;
use super::support::{Cooldowns, lock, routing_config, two_deployments};
use crate::completion_ports::routing::{RoutingAdapter, ToolCallViews};

struct Views {
    cache: Arc<DualLocalCache>,
    teams: Mutex<Vec<Option<String>>>,
}

impl ToolCallViews for Views {
    fn view(&self, caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        lock(&self.teams).push(caller.and_then(team_id).map(str::to_owned));
        Arc::clone(&self.cache)
    }
}

struct Window;

impl TokenLimits for Window {
    fn max_input_tokens(&self, spec: &DeploymentSpec, _model: &str) -> Option<usize> {
        (spec.model_name == "chat").then_some(100)
    }
}

#[derive(Default)]
struct Recorded(Mutex<Vec<Message>>);

#[async_trait]
impl TokenCounter for Recorded {
    async fn count_messages(
        &self,
        messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        lock(&self.0).extend_from_slice(messages);
        Ok(messages.len())
    }
}

fn cached_view() -> Arc<Views> {
    let views = Arc::new(Views {
        cache: Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap()),
        teams: Mutex::new(Vec::new()),
    });
    let call = r#"{"type":"function","id":"c1","function":{"name":"weather","arguments":"{}"}}"#;
    views
        .cache
        .set("c1", serde_json::from_str(call).unwrap(), Ttl::Absent);
    views
}

#[rstest]
#[case::absent(None, true)]
#[case::null(Some(Json::Null), true)]
#[case::limit(Some(Json::Text("x".repeat(100))), true)]
#[case::over_limit(Some(Json::Text("x".repeat(101))), false)]
#[tokio::test]
async fn eligibility_counts_only_explicit_input(#[case] input: Option<Json>, #[case] fits: bool) {
    let views = cached_view();
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.tool_calls = Arc::<Views>::clone(&views);
    config.tokens = Arc::new(Chars::default());
    config.limits = Arc::new(Window);
    let routing = RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    };
    let retained = Json::Text("y".repeat(150));
    let mut request = RequestMap::from([(String::from("input"), retained.clone())]);
    let answer = routing
        .can_serve(EligibilityProbe {
            model_group: "chat",
            messages: None,
            input: input.as_ref(),
            request_kwargs: &mut request,
            health_check_probe: true,
        })
        .await;
    if fits {
        assert!(answer.unwrap());
    } else {
        assert!(matches!(
            answer,
            Err(EligibilityError::ContextWindowExceeded { .. })
        ));
    }
    assert_eq!(request["input"], retained);
    assert_eq!(
        lock(&views.teams).is_empty(),
        matches!(input, None | Some(Json::Null))
    );
}

#[tokio::test]
async fn counts_the_callers_tool_call() {
    let fields = serde_json::from_str(r#"{"team_id":"owner"}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let views = cached_view();
    let counter = Arc::new(Recorded::default());
    let mut config = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    config.tool_calls = Arc::<Views>::clone(&views);
    config.tokens = Arc::<Recorded>::clone(&counter);
    config.limits = Arc::new(Window);
    let routing = RoutingAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(config),
    };
    let request: RequestMap = serde_json::from_str(
        r#"{
        "input":[{"type":"function_call_output","call_id":"c1","output":"sunny"}],
        "metadata":{"user_api_key_auth":{"team_id":"forged"}}
    }"#,
    )
    .unwrap();
    let selection = Selection("chat", &Json::Null, None, &request, Some(&caller), None);
    routing.select(&selection).await.unwrap();
    assert_eq!(*lock(&views.teams), vec![Some(String::from("owner"))]);
    let history = lock(&counter.0);
    let [assistant, tool] = history.as_slice() else {
        panic!("the tool output must include the earlier assistant call");
    };
    assert_eq!(assistant.role, "assistant");
    let calls = assistant.tool_calls.as_ref().unwrap();
    assert_eq!(calls.first().unwrap().function.arguments, "{}");
    assert_eq!(tool.tool_call_id.as_deref(), Some("c1"));
    drop(history);
}
