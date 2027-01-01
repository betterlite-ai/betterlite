#![cfg(test)]

use super::super::{
    Call,
    managed::TurnLogging,
    tests::{Trace, network::server},
    transport::target_url,
};
use super::{ResponsesAttempt, logging::Native, plan::prepare};
use crate::api::realtime_websocket_route::attempt::tests::{missing, test_log};
use crate::app::inference::completion_target::{Client, targets::DeploymentPick};
use crate::app::inference::router_calls::websocket_executors::{WebsocketAttempt, take_state};
use crate::app::inference::router_completion::tests::install_router;
use crate::pre_call::route_type::RouteType;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::responses_ws_native::logging::WsNativeLogging as _;
use betterlite_core::cost::realtime::responses_ws::billing;
use betterlite_error::error::class_message;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::error::{class_status, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn handoff_unknown_key() {
    missing(ResponsesAttempt::NAME).await;
}

#[tokio::test]
async fn classify_missing_azure_base() {
    let state = server("https://provider.test");
    let mut row = state.executor.deployments.first().unwrap().clone();
    row.api_base.clear();
    let error = target_url(&row, "test", "azure").unwrap_err();
    assert_eq!(class_status(&error), None);
    assert_eq!(
        class_message(&error),
        "api_base is required for Azure WebSocket"
    );
}

struct Fixed(Client, ChatDeployment);

impl DeploymentPick for Fixed {
    fn client(&self) -> &Client {
        &self.0
    }

    fn pick(&self, _request: &RequestMap) -> Result<ChatDeployment, CallError> {
        Ok(self.1.clone())
    }
}

fn attempt_for(state: &Arc<ServerState>, handle: &LoggingHandle) -> ResponsesAttempt {
    let call = Call {
        socket: Arc::new(Trace::default()),
        key: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        context: None,
        rule: None,
        logging: Arc::new(StreamLoggingObject {
            slot: Mutex::new(None),
            dispatch: Arc::new(TurnLogging),
        }),
        state: Arc::clone(&handle.state),
        data: Object::new(),
        route_type: RouteType::ResponsesWebsocket,
    };
    ResponsesAttempt {
        server: Arc::clone(state),
        call,
        router: Router::new(),
        returned: Arc::default(),
    }
}

#[tokio::test]
async fn state_back_after_raise() {
    let state = server("https://provider.test");
    let mut row = state.executor.deployments.first().unwrap().clone();
    row.provider = Provider::Unsupported {
        model: "azure/gpt-4o".to_owned(),
    };
    row.api_base.clear();
    let handle = test_log(&state, ResponsesAttempt::NAME);
    let id = handle.state.lock().unwrap().litellm_call_id.clone();
    let fixed = Fixed(Client::over_calls(&state, state.chat_calls().unwrap()), row);
    let attempt = attempt_for(&state, &handle);
    let error = attempt
        .run(RequestMap::new(), &fixed, &handle)
        .await
        .unwrap_err();
    assert_eq!(
        class_message(&error),
        "api_base is required for Azure WebSocket"
    );
    assert_eq!(handle.state.lock().unwrap().litellm_call_id, id);
    assert!(attempt.call.logging.slot.lock().unwrap().is_none());
}

#[rstest]
#[case::eu_success("eu.api.openai.com", Some("eu"), false, 77)]
#[case::eu_partial("eu.api.openai.com", Some("eu"), true, 77)]
#[case::us_success("us.api.openai.com", Some("us"), false, 77)]
#[case::us_partial("us.api.openai.com", Some("us"), true, 77)]
#[case::standard_success("api.openai.com", None, false, 70)]
#[case::standard_partial("api.openai.com", None, true, 70)]
#[tokio::test]
async fn regional_cost(
    #[case] host: &str,
    #[case] region: Option<&str>,
    #[case] partial: bool,
    #[case] expected: i64,
) {
    let name = "gpt-6-astra";
    let state = regional_server(host, name);
    let row = state.executor.deployments.first().unwrap();
    let args = RequestMap::new();
    let plan = prepare(&state, row, &args, "openai", name.to_owned())
        .await
        .unwrap();
    let attempt = billable(&state, name);
    let object = &attempt.call.logging;
    let native = Native::start(&attempt, &plan, &args).unwrap();
    native.connecting();
    native.pre_call("{}", "");
    let completed = r#"{"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}"#;
    let events = vec![serde_json::from_str(completed).unwrap()];
    if partial {
        let usage = billing(events).unwrap();
        let partial_price = native.response_cost(&usage).unwrap_or_default();
        native.record_partial_usage(&usage.usage, partial_price);
        native.dispatch_failure(plain_error("failed"), String::new(), true);
    } else {
        native.dispatch_success(events, true);
    }
    native.finish().await;
    let logged_region =
        object.read(&mut |log| text(&log.litellm_params, "data_residency").map(str::to_owned));
    assert_eq!(logged_region.unwrap().as_deref(), region);
    let price = object.read(&mut |log| log.model_call_details.get("response_cost").cloned());
    let Some(Some(Json::Number(cost))) = price else {
        panic!("missing response cost")
    };
    assert_eq!(
        Decimal::from_str(&cost.to_string()).unwrap(),
        Decimal::new(expected, 5)
    );
}

fn billable(state: &Arc<ServerState>, name: &str) -> ResponsesAttempt {
    let handle = test_log(state, ResponsesAttempt::NAME);
    let attempt = attempt_for(state, &handle);
    let logging = take_state(state, name, ResponsesAttempt::NAME, &handle).unwrap();
    let object = &attempt.call.logging;
    *object.slot.lock().unwrap() = Some(StreamLoggingState {
        correlation: logging.correlation.own.clone(),
        logging,
    });
    attempt
}

fn regional_server(host: &str, name: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: primary
    litellm_params: {{model: openai/{name}, api_base: https://{host}/v1, api_key: sk-provider}}"
    );
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let state = state_for(&config);
    assert!(install_router(&state, false));
    state
}
