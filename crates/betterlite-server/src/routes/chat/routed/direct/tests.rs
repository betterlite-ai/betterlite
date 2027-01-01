#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::types::RouterStream as _;
use futures_util::{StreamExt as _, stream};
use rstest::rstest;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

use super::{CompletionCall, DirectChunks};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::router_calls;
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::routes::chat::tests::router_calls::{booted, config};

#[rstest]
#[case::direct(true)]
#[case::agent_bridge(false)]
#[tokio::test]
async fn dispatch_records_the_attempt_on_the_pre_call_state(#[case] supplied: bool) {
    let source = "model_list:\n  - {model_name: mock, model_info: {id: gpt-4o}, litellm_params: {model: openai/other, mock_response: ok}}\n";
    let (_app, state) = booted(&config(source)).await;
    let original = logging(0.0).state;
    let passed = supplied.then(|| Arc::clone(&original));
    let fallback = if supplied {
        logging(0.0).state
    } else {
        Arc::clone(&original)
    };
    let direct = CompletionCall {
        caller: None,
        router: router_calls(&state).unwrap().completion,
        tasks: TaskTracker::new(),
        failure: Arc::new(FailureExit::for_server(&state).unwrap()),
        redactor: Arc::clone(&state.redactor),
        logging: fallback,
    };
    let data = serde_json::from_str(r#"{"model":"openai/gpt-4o","messages":[{"role":"user","content":"hi"}],"api_base":"http://127.0.0.1:1/v1","api_key":"test-key","metadata":{"model_group":"direct"}}"#).unwrap();
    direct.dispatch(data, passed).await.unwrap();
    let recorded = original.lock().unwrap();
    let params = &recorded.litellm_params;
    assert_eq!(
        params.get("api_base"),
        Some(&Json::Text("http://127.0.0.1:1/v1".to_owned()))
    );
    let Some(Json::Object(metadata)) = params.get("metadata") else {
        panic!("missing pre-call metadata");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text("direct".to_owned()))
    );
}

#[tokio::test]
async fn closing_a_direct_stream_discards_pending_events() {
    let mut stream = DirectChunks {
        items: stream::iter([Ok(Json::Null)]).boxed(),
        hidden: JsonObject::new(),
    };
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}
