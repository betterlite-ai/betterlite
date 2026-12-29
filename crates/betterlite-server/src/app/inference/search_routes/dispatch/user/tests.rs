#![cfg(test)]

use std::error::Error as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::mock_testing::raise_mock_rate_limit;
use betterlite_router::search_tool_routing::attempt::select_attempt;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolList};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::timeout::TimeoutError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AsyncAttempt, RouterError};
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};
use rstest::rstest;

use super::super::prepare_tool;
use super::{SearchHop, selection_failure};
use crate::app::inference::search_routes::pipeline::SearchSteps;
use crate::app::inference::user_router::{UserRouter, UserRouterSource};
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::tool("Search tool 'web' failed to connect")]
#[case::provider("Provider rejected 'web'")]
fn partial_selection_messages_remain_unclassified(#[case] message: &str) {
    assert!(!selection_failure(message));
}

#[tokio::test]
async fn empty_tool_does_not_default_to_model() {
    let source = UserRouterSource {
        state: state_for(&empty_config()),
    };
    let user = source
        .build_for_call(Json::Object(RequestMap::new()))
        .await
        .unwrap();
    let router = user.router.get().unwrap();
    let mut args = serde_json::from_str(r#"{"model":"web","search_tool_name":""}"#).unwrap();
    let error = prepare_tool(&router, &mut args, true).unwrap_err();
    assert_eq!(
        class_message(&error.class),
        "search_tool_name or model parameter is required for search"
    );
}

async fn search_with_tools(config: &str) -> UserRouter {
    let source = UserRouterSource {
        state: state_for(&empty_config()),
    };
    source
        .build_for_call(serde_json::from_str(config).unwrap())
        .await
        .unwrap()
}

#[derive(Default)]
struct Exhausted(AtomicUsize);

#[async_trait]
impl AsyncAttempt for Exhausted {
    async fn call(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(RouterError::from("no retries left"))
    }
}

async fn run_exhausted(user: &UserRouter, request: &str) -> (RouterError, usize) {
    let args = serde_json::from_str(request).unwrap();
    let caller = Arc::new(master_caller().principal.source_key.0.unwrap());
    let run = SearchSteps::fallback_run(&user.calls.completion, args, caller);
    let attempt = Arc::new(Exhausted::default());
    let Err(error) = user
        .search_fallbacks
        .run(Box::new(run), Arc::<Exhausted>::clone(&attempt))
        .await
    else {
        panic!("an exhausted attempt cannot return a search response");
    };
    (error, attempt.0.load(Ordering::Relaxed))
}

#[tokio::test]
async fn expired_search_deadline_preserves_its_source_before_dispatch() {
    let user = search_with_tools(r#"{"timeout":0}"#).await;
    let (error, attempts) = run_exhausted(&user, r#"{"model":"web"}"#).await;
    assert_eq!(attempts, 0);
    assert_eq!(error.class.metadata().status_code, 408);
    assert!(error.source().is_some());
    assert_eq!(
        error.routing_timeout.as_deref(),
        Some(&TimeoutError::DeadlineExpired)
    );
}

#[tokio::test]
async fn ordinary_attempts_do_not_delegate_nested_search_fallbacks() {
    let user = search_with_tools(
        r#"{"fallbacks":[{"primary":[{"model":"secondary","fallbacks":["web"]}]}]}"#,
    )
    .await;
    let (_, attempts) = run_exhausted(&user, r#"{"model":"primary","num_retries":0}"#).await;
    assert_eq!(attempts, 2);
}

#[tokio::test]
async fn outer_walk_counts_configured_tools_but_has_no_retries_left() {
    let config = r#"{"search_tools":[
        {"search_tool_name":"web"},{"search_tool_name":"web"},{"search_tool_name":"other"}
    ]}"#;
    let source = UserRouterSource {
        state: state_for(&empty_config()),
    };
    let user = source
        .build_for_call(serde_json::from_str(config).unwrap())
        .await
        .unwrap();
    let router = user.router.get().unwrap();
    assert_eq!(router.search_tools.matching("web").unwrap().len(), 2);
    assert!(router.search_tools.matching("absent").is_err());
    let random = &source.state.executor.random;
    let seed = 42_u64;
    let mut expected = StdRng::seed_from_u64(seed);
    *random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let (_, attempts) = run_exhausted(&user, r#"{"model":"web","num_retries":2}"#).await;
    assert_eq!(attempts, 1);
    let _fork = StdRng::from_rng(&mut expected);
    assert_eq!(random.lock().unwrap().next_u64(), expected.next_u64());
}

struct EchoCaller(Arc<UserAPIKeyAuth>);

#[async_trait]
impl GenericCallExecutor for EchoCaller {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert!(Arc::ptr_eq(&request.caller.unwrap(), &self.0));
        Ok(GenericOutcome::Json(Json::Object(request.args)))
    }
}

#[tokio::test]
async fn selected_tool_receives_the_authenticated_caller() {
    let user = search_with_tools(
        r#"{"search_tools":[
        {"search_tool_name":"web","litellm_params":{"search_provider":"serper"}}
    ]}"#,
    )
    .await;
    let hop = SearchHop::from(&user);
    let caller = Arc::new(master_caller().principal.source_key.0.unwrap());
    let executor = Arc::new(EchoCaller(Arc::clone(&caller)));
    let args = serde_json::from_str(r#"{"model":"web"}"#).unwrap();
    hop.run(args, caller, executor).await.unwrap();
}

#[tokio::test]
async fn search_draws_from_the_server_random_source() {
    let state = state_for(&empty_config());
    let source = UserRouterSource {
        state: Arc::clone(&state),
    };
    let config = r#"{"search_tools":[
        {"search_tool_name":"web","litellm_params":{"search_provider":"first"}},
        {"search_tool_name":"web","litellm_params":{"search_provider":"second"}}
    ]}"#;
    let user = source
        .build_for_call(serde_json::from_str(config).unwrap())
        .await
        .unwrap();
    let hop = SearchHop::from(&user);
    let caller = Arc::new(master_caller().principal.source_key.0.unwrap());
    let executor = Arc::new(EchoCaller(Arc::clone(&caller)));
    let seed = 42_u64;
    let mut expected = StdRng::seed_from_u64(seed);
    *state.executor.random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let args = serde_json::from_str(r#"{"model":"web"}"#).unwrap();
    let AsyncAnswer::Response(body) = hop.run(args, caller, executor).await.unwrap() else {
        panic!("expected a search response");
    };
    let Json::Object(fields) = *body else {
        panic!("expected the selected tool's arguments");
    };
    let mut draw = StdRng::from_rng(&mut expected);
    let router = user.router.get().unwrap();
    let pick = select_attempt(&router.search_tools, "web", &RequestMap::new(), &mut draw).unwrap();
    assert_eq!(
        fields.get("search_provider"),
        Some(&Json::Text(pick.search_provider))
    );
    assert_eq!(
        state.executor.random.lock().unwrap().next_u64(),
        expected.next_u64()
    );
}

struct ThrottleFirst {
    tools: Arc<SearchToolList>,
    second: SearchToolEntry,
}

#[async_trait]
impl GenericCallExecutor for ThrottleFirst {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert!(request.caller.is_some());
        assert_eq!(
            request.args.get("search_provider"),
            Some(&Json::Text("serper".to_owned()))
        );
        // Swap the available row between draws so the retry always selects the incomplete tool.
        self.tools.replace(vec![self.second.clone()]);
        request
            .args
            .insert("mock_testing_rate_limit_error".to_owned(), Json::Bool(true));
        let class = raise_mock_rate_limit(&mut request.args, Some("web"), &[]).unwrap_err();
        assert_eq!(class.metadata().status_code, 429);
        Err(GenericError::from(class))
    }
}

#[tokio::test]
async fn retry_selecting_same_name_without_provider_supersedes_rate_limit() {
    let config = r#"{"num_retries":0,"search_tools":[
        {"search_tool_name":"web","litellm_params":{"search_provider":"serper"}},
        {"search_tool_name":"web"}
    ]}"#;
    let user = search_with_tools(config).await;
    let tools = Arc::clone(&user.router.get().unwrap().search_tools);
    let hop = SearchHop::from(&user);
    let caller = Arc::new(master_caller().principal.source_key.0.unwrap());
    let entries = tools.matching("web").unwrap();
    let [first, second] = entries.as_slice() else {
        panic!("expected both same-name tools");
    };
    tools.replace(vec![first.clone()]);
    let executor = Arc::new(ThrottleFirst {
        tools,
        second: second.clone(),
    });
    let args = serde_json::from_str(r#"{"model":"web","num_retries":1}"#).unwrap();
    let Err(failure) = hop.run(args, caller, executor).await else {
        panic!("the retry must fail before dispatch");
    };
    let class = hop.exhausted(failure.class);
    assert_eq!(class.metadata().status_code, 400);
    assert_eq!(
        class_message(&class),
        "search_provider not found in litellm_params for search tool 'web'"
    );
}
