use rstest::rstest;

use super::USER;
use super::support::{Harness, request};
use crate::call_wrapper::target::CallTarget as _;

// the router's _update_kwargs_with_deployment writes the pick's model_info; a call without its id keys by the model
#[rstest]
#[case::router_deployment_id(r#","model_info":{"id":"gpt-4o-mini"}"#, "gpt-4o-mini")]
#[case::no_model_info("", "gpt-4o")]
#[case::model_info_without_id(r#","model_info":{"db_model":false}"#, "gpt-4o")]
#[case::id_not_text(r#","model_info":{"id":7}"#, "gpt-4o")]
#[case::null_model_info(r#","model_info":null"#, "gpt-4o")]
#[tokio::test]
async fn a_chat_call_dispatches_to_the_deployment_its_model_info_names(
    #[case] model_info: &str,
    #[case] deployment: &str,
) {
    let harness = Harness::new();
    let target = harness.target();
    let call = request(&format!(
        r#"{{"model":"gpt-4o","messages":[{USER}]{model_info}}}"#
    ));
    target.call(call, None).await.unwrap();
    let seen = harness.chat.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].deployment, deployment);
}
