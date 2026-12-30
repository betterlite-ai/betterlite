use super::blocked_create_body_and_stream::Block;
use crate::api::responses_routes::blocked::{
    BlockedRequest, CreateGuardrail as _, FailureDispatch as _, FailureReporter, raised_error,
};
use crate::app::inference::failure_logging::tests::{CALL_ID, exit, request_state};
use crate::guardrails::callback_caps::errors::HttpException;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::testing::proxy_logging;
use crate::routes::tests::{empty_config, state_for};
use betterlite_openai::openai_base_config::Object;

// the create handler awaits post_call_failure_hook and drops what it answers, so a replacement changes nothing
#[rstest::rstest]
#[case::original(None)]
#[case::replacement(Some(HttpException { status: 429, detail: String::from("callback rejected") }))]
#[tokio::test]
async fn failure_reporter_runs_the_hook_step_once_on_the_requests_state(
    #[case] replacement: Option<HttpException>,
) {
    let server = state_for(&empty_config());
    let seen = record_failures(&server);
    let test = proxy_logging().unwrap();
    test.hooks.set_failure(replacement);
    let exit = exit(&server, &test);
    let state = request_state(&exit, "{}");
    let error = Block.check(&Object::new()).await.unwrap_err();
    let auth = default_management_auth(None).unwrap();
    let request = BlockedRequest {
        auth: &auth,
        exit: &exit,
        logging: &state,
    };
    let Ok(()) = FailureReporter.report(&error, request).await else {
        panic!("the reporter should leave the block to the route");
    };
    assert_eq!(test.hooks.calls().failures, 1);
    let handed = test.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    // the hook was handed the request's own logging object, so a proxy-only log carries its call id
    let raised = raised_error(&error).unwrap();
    handed[0].async_failure_handler(&raised, "").await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}
