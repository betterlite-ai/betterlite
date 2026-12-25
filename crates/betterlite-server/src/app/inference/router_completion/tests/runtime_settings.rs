use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;

use super::{
    ANSWER_JSON, chat_request, environment, hidden_model_id, install_router, response_body,
    state_from,
};
use crate::app::inference::router_completion::router_completion;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const UPSTREAM_ERROR: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;

// one deployment, and no retries until update_settings says otherwise
fn single_deployment(api_base: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {api_base}\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

#[tokio::test]
async fn applied_num_retries_carry_a_500_on_to_the_200() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &JSON_HEADERS, UPSTREAM_ERROR),
        reply("200 OK", &JSON_HEADERS, ANSWER_JSON),
    ])
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    // the SDK target reads the environment's base until B9946 hands it the picked deployment's api_base
    let mut variables = environment();
    variables.insert(String::from("OPENAI_BASE_URL"), api_base.clone());
    let state = state_from(&single_deployment(&api_base), &variables);
    assert!(install_router(&state, false));
    let values = BTreeMap::from([(String::from("num_retries"), JsonValue::from(1_i64))]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    *state.shared.router.get().unwrap().applied.write().unwrap() = Arc::new(applied);
    let completion = router_completion(&state).unwrap().completion;
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(hidden_model_id(&body), Some("dep-one"));
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
}
