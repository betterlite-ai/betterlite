#![cfg(test)]

use super::super::{
    Call,
    managed::TurnLogging,
    tests::{Trace, network::server},
    transport::target_url,
};
use super::ResponsesAttempt;
use crate::api::realtime_websocket_route::attempt::tests::{missing, test_log};
use crate::app::inference::completion_target::{Client, targets::DeploymentPick};
use crate::app::inference::router_calls::websocket_executors::WebsocketAttempt;
use crate::pre_call::route_type::RouteType;
use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::error::class_message;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::error::class_status;
use std::collections::BTreeMap;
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
    let fixed = Fixed(Client::over_calls(&state, state.chat_calls().unwrap()), row);
    let attempt = ResponsesAttempt {
        server: state,
        call,
        router: Router::new(),
        returned: Arc::default(),
    };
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
