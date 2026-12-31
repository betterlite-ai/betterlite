use betterlite_models::decisions::Json;

use super::USER;
use super::support::{Harness, dig, json, request};
use crate::call_wrapper::target::CallTarget as _;

// finish_arguments lays the row's litellm_params under the caller's kwargs, so the row's api_base, api_key and extra_body arrive beside top_k
#[tokio::test]
async fn plain_row_body_carries_provider_params() {
    let harness = Harness::new();
    let row = r#""metadata":{"model_group":"gpt"},"model_info":{"id":"gpt-4o-mini"},"api_base":"https://row.test/v1","api_key":"sk-row","extra_body":{"guided_choice":["a","b"]}"#;
    let call = request(&format!(
        r#"{{"model":"gpt-4o-mini","messages":[{USER}],{row},"top_k":10}}"#
    ));
    harness.target().call(call, None).await.unwrap();
    let seen = harness.chat.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].deployment, "gpt-4o-mini");
    let body = json(&seen[0].body);
    let expected = json(r#"{"guided_choice":["a","b"],"top_k":10}"#);
    assert_eq!(dig(&body, &["extra_body"]), Some(&expected));
    let Json::Object(fields) = &body else {
        panic!("the chat body is an object");
    };
    let leaked = ["top_k", "api_key", "api_base", "metadata", "model_info"]
        .into_iter()
        .filter(|key| fields.contains_key(*key))
        .collect::<Vec<_>>();
    assert_eq!(leaked, Vec::<&str>::new());
}
