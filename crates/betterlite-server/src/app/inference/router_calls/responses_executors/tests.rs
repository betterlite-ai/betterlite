#![cfg(test)]

use super::{EMBED_CONFIG, answering_upstream, installed, json_request, object, router_calls};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::responses_executors::responses_executors;
use crate::app::inference::router_completion::proxy_seam;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use chrono::{DateTime, Utc};

#[tokio::test]
async fn responses_executors_register_the_async_create_name() {
    let state = installed(EMBED_CONFIG);
    let calls = router_calls(&state).unwrap();
    let _executor = calls.call_types.executors.executor("aresponses").unwrap();
    assert!(calls.call_types.executors.executor("responses").is_err());
}

#[tokio::test]
async fn responses_executors_use_the_startup_row_by_id() {
    let upstream = answering_upstream(
        r#"{"id":"resp_a","object":"response","model":"gpt-4o","created_at":123,"output":[],"status":"completed","parallel_tool_calls":true,"tools":[],"tool_choice":"auto"}"#,
    );
    let state = installed(&format!(
        "model_list:\n  - model_name: main\n    model_info: {{id: startup}}\n    litellm_params: {{model: openai/gpt-4o, api_base: http://{}/v1, api_key: sk-startup}}\n",
        upstream.address
    ));
    let seam = proxy_seam(&state).unwrap();
    let mut list = responses_executors(&state, &seam, || DateTime::<Utc>::UNIX_EPOCH).unwrap();
    let (name, executor) = list.pop().unwrap();
    assert_eq!(name, "aresponses");
    let request = GenericRequest {
        call_type: "aresponses".to_owned(),
        args: json_request(
            r#"{"model":"openai/gpt-4o","input":"hello","model_info":{"id":"startup"}}"#,
        ),
        logging: Some(logging(0.0_f64)),
        caller: None,
    };
    let GenericOutcome::Json(Json::Object(body)) = executor.call(request).await.unwrap() else {
        panic!("expected a Responses object")
    };
    let hidden = object(body.get("_hidden_params"));
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text("startup".to_owned()))
    );
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(format!("http://{}/v1", upstream.address)))
    );
    assert_eq!(
        hidden["_response_ms"],
        serde_json::from_str::<Json>("0.0").unwrap()
    );
    assert!(hidden.contains_key("additional_headers"));
    assert!(
        upstream
            .finish()
            .unwrap()
            .head
            .contains("Bearer sk-startup")
    );
}
