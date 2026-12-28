#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::mock_testing::raise_mock_rate_limit;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolList};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use rstest::rstest;

use super::super::prepare_tool;
use super::{SearchHop, selection_failure};
use crate::app::inference::user_router::UserRouterSource;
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
    let error = prepare_tool(&router, &mut args).unwrap_err();
    assert_eq!(
        class_message(&error.class),
        "search_tool_name or model parameter is required for search"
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
    let source = UserRouterSource {
        state: state_for(&empty_config()),
    };
    let config = r#"{"num_retries":0,"search_tools":[
        {"search_tool_name":"web","litellm_params":{"search_provider":"serper"}},
        {"search_tool_name":"web"}
    ]}"#;
    let user = source
        .build_for_call(serde_json::from_str(config).unwrap())
        .await
        .unwrap();
    let router = user.router.get().unwrap();
    let tools = Arc::clone(&router.search_tools);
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
    let hop = SearchHop {
        search: Arc::clone(&user.calls.call_types.search),
        denial: None,
        provider_ran: Arc::default(),
    };
    let caller = Arc::new(master_caller().principal.source_key.0.unwrap());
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
