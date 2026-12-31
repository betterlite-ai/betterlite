#![cfg(test)]

use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};

use super::text_executors;
use crate::app::inference::router_calls::{completion_parts, proxy_seam};
use crate::state::ServerState;

pub(in crate::app::inference::router_calls) async fn check_rows(state: &Arc<ServerState>) {
    let seam = proxy_seam(state).unwrap();
    let completion = completion_parts(state).unwrap().completion;
    let registered = text_executors(state, &seam, &completion).unwrap();
    let names: Vec<_> = registered.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["atext_completion", "aembedding"]);
    let request = GenericRequest {
        call_type: String::from("aembedding"),
        args: serde_json::from_str(r#"{"model":"openai/text-embedding-3-small","input":["first","second"],"model_info":{"id":"embed-one"}}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let answer = registered[1].1.call(request).await.unwrap();
    let GenericOutcome::Json(Json::Object(body)) = answer else {
        panic!("expected an embedding body");
    };
    let Json::Object(hidden) = &body["_hidden_params"] else {
        panic!("expected the deployment metadata");
    };
    assert_eq!(hidden["model_id"], Json::Text("embed-one".to_owned()));
    assert_eq!(
        hidden["api_base"],
        Json::Text(state.executor.deployments[0].api_base.clone())
    );
    assert!(hidden.contains_key("_response_ms"));
    assert!(hidden.contains_key("additional_headers"));
    assert!(hidden.contains_key("litellm_model_name"));
}
