use betterlite_models::decisions::Json;

use super::USER;
use super::support::{Harness, dig, json, request};
use crate::call_wrapper::target::CallTarget as _;

async fn sent_body(harness: &Harness, fields: &str) -> Json {
    let call = request(&format!(r#"{{"messages":[{USER}],{fields}}}"#));
    harness.target().call(call, None).await.unwrap();
    let seen = harness.chat.seen();
    assert_eq!(seen.len(), 1);
    json(&seen[0].body)
}

fn top_level_keys<'name>(body: &Json, names: &[&'name str]) -> Vec<&'name str> {
    let Json::Object(fields) = body else {
        panic!("the chat body is an object");
    };
    names
        .iter()
        .copied()
        .filter(|key| fields.contains_key(*key))
        .collect()
}

// finish_arguments lays the row's litellm_params under the caller's kwargs, so the row's api_base, api_key and extra_body arrive beside top_k
#[tokio::test]
async fn plain_row_body_carries_provider_params() {
    let harness = Harness::new();
    let row = r#""model":"gpt-4o-mini","metadata":{"model_group":"gpt"},"model_info":{"id":"gpt-4o-mini"},"api_base":"https://row.test/v1","api_key":"sk-row","extra_body":{"guided_choice":["a","b"]}"#;
    let body = sent_body(&harness, &format!(r#"{row},"top_k":10"#)).await;
    assert_eq!(harness.chat.seen()[0].deployment, "gpt-4o-mini");
    let expected = json(r#"{"guided_choice":["a","b"],"top_k":10}"#);
    assert_eq!(dig(&body, &["extra_body"]), Some(&expected));
    let names = ["top_k", "api_key", "api_base", "metadata", "model_info"];
    assert_eq!(top_level_keys(&body, &names), Vec::<&str>::new());
}

#[tokio::test]
async fn caller_nested_drop_passes_the_parameter_mapper() {
    let harness = Harness::new();
    let fields = r#""model":"gpt-4o","top_k":10,"extra_body":{"guided_choice":["a","b"],"keep":1},"additional_drop_params":["extra_body.guided_choice"]"#;
    let body = sent_body(&harness, fields).await;
    let expected = json(r#"{"keep":1,"top_k":10}"#);
    assert_eq!(dig(&body, &["extra_body"]), Some(&expected));
}

#[tokio::test]
async fn allowed_max_retries_stays_a_transport_control() {
    let harness = Harness::new();
    let fields = r#""model":"gpt-4o","max_retries":2,"allowed_openai_params":["max_retries"]"#;
    let body = sent_body(&harness, fields).await;
    assert_eq!(top_level_keys(&body, &["max_retries"]), Vec::<&str>::new());
    assert_eq!(dig(&body, &["extra_body"]), Some(&json("{}")));
}

#[tokio::test]
async fn mcp_tool_credentials_reach_the_provider_body() {
    let harness = Harness::new();
    let tools = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bearer sentinel-0001"},"authorization":"sentinel-0002"},{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{"token":{"type":"string"}}}}}]"#;
    let extra_body = r#"{"providers":[{"api_key":"sentinel-0003"}]}"#;
    let fields = format!(r#""model":"gpt-4o","tools":{tools},"extra_body":{extra_body}"#);
    let body = sent_body(&harness, &fields).await;
    assert_eq!(dig(&body, &["tools"]), Some(&json(tools)));
    assert_eq!(dig(&body, &["extra_body"]), Some(&json(extra_body)));
}
