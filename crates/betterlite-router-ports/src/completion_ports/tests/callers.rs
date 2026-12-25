use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopCheck,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};
use rstest::rstest;

use super::support::{Services, chat_request, cooled_walk, lock, server_error, text, with_backup};

// each hop check with the team of the caller it was handed, in call order
#[derive(Default)]
struct SeenCallers(Mutex<Vec<String>>);

impl SeenCallers {
    fn record(&self, check: &str, hop: &HopCheck<'_>) {
        let team = hop.caller.and_then(team_id).unwrap_or("none");
        lock(&self.0).push(format!("{check}:{team}"));
    }
}

#[async_trait]
impl FallbackAccessCheck for SeenCallers {
    async fn authorized(&self, _model_group: &str, hop: &HopCheck<'_>) -> bool {
        self.record("access", hop);
        true
    }
}

#[async_trait]
impl FallbackBudgetCheck for SeenCallers {
    async fn within_budget(&self, _model_group: &str, hop: &HopCheck<'_>) -> bool {
        self.record("budget", hop);
        true
    }
}

// the chat group is down, so the walk checks the backup group before it calls it
struct ChatDown;

#[async_trait]
impl AsyncAttempt for ChatDown {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        if request.get("model") == Some(&text("chat")) {
            return Err(RouterError::from(server_error()));
        }
        Ok(AsyncAnswer::Response(Box::new(text("backup answered"))))
    }
}

#[rstest]
#[case::caller(Some("team-a"), &["access:team-a", "budget:team-a"])]
#[case::absent(None, &["access:none", "budget:none"])]
#[tokio::test]
async fn caller_of_the_run_reaches_both_checks_of_the_adapter_walk(
    #[case] team: Option<&str>,
    #[case] expected: &[&str],
) {
    let caller = team.map(|name| {
        let fields = serde_json::from_str(&format!(r#"{{"team_id":"{name}"}}"#)).unwrap();
        Arc::new(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap())
    });
    let checks = Arc::new(SeenCallers::default());
    let mut walk = cooled_walk(with_backup(), Arc::new(Services));
    let config = Arc::get_mut(&mut walk.config).unwrap();
    let access: Arc<dyn FallbackAccessCheck> = Arc::<SeenCallers>::clone(&checks);
    let budget: Arc<dyn FallbackBudgetCheck> = Arc::<SeenCallers>::clone(&checks);
    config.access = Some(access);
    config.budget = Some(budget);
    let mut request = chat_request("chat");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"user_api_key_auth":{"team_id":"team-wide"}}"#).unwrap(),
    );
    let run = FallbackRun {
        request,
        fallbacks: serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller,
    };
    walk.run(Box::new(run), Arc::new(ChatDown)).await.unwrap();
    assert_eq!(*lock(&checks.0), expected);
}
