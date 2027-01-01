#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_error::error::class_message;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use rstest::rstest;

use super::{
    EMBED_CONFIG, assemble, completion_parts, installed, json_request, proxy_seam, sdk_call,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::chat_target::tests::delivery;

struct Failing;

#[async_trait]
impl GenericCallExecutor for Failing {
    async fn call(&self, _request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        Err(GenericError::from(plain_error("read failed")))
    }
}

#[rstest]
#[case::get("aget_responses")]
#[case::delete("adelete_responses")]
#[case::cancel("acancel_responses")]
#[case::input_items("alist_input_items")]
#[tokio::test]
async fn attempt_executor_read_logs_one_failure_and_writes_no_model_info(#[case] name: &str) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let listed: Arc<dyn GenericCallExecutor> = Arc::new(Failing);
    let calls = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        completion_parts(&state).unwrap(),
        vec![(name.to_owned(), listed)],
        sdk_call(&state),
    )
    .unwrap();
    let handle = logging(0.0);
    name.clone_into(&mut handle.state.lock().unwrap().call_type);
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: json_request(r#"{"model":"embed","model_info":{"id":"embed-one"}}"#),
        logging: Some(handle.clone()),
        caller: None,
    };
    let wrapped = calls.call_types.executors.executor(name).unwrap();
    let Err(error) = wrapped.call(request).await else {
        panic!("the read failed");
    };
    assert_eq!(class_message(&error.class()), "read failed");
    assert_eq!(seen.asynchronous.lock().unwrap().len(), 1);
    assert!(
        !handle
            .state
            .lock()
            .unwrap()
            .litellm_params
            .contains_key("model_info")
    );
}
