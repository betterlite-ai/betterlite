#![cfg(test)]

use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_semantic::{EmbedError, Embedder as _};

use super::text_executors;

use crate::app::inference::router_calls::embedder::router_embedder;
use crate::app::inference::router_calls::tests::{
    EMBED_CONFIG, answering_upstream, caller, installed,
};
use crate::app::inference::router_calls::{completion_parts, proxy_seam};

pub(in crate::app::inference::router_calls) async fn check_rows(response: &str) {
    let upstream = answering_upstream(response);
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let registered = text_executors(&state, &seam, &completion);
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
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer deployment-key"));
}

#[tokio::test]
async fn router_error_is_an_embedding_failure() {
    let headers = [("content-type", "application/json")];
    let body = r#"{"error":{"message":"bad input","type":"invalid_request_error"}}"#;
    let upstream = serve(reply("400 Bad Request", &headers, body), Duration::ZERO).unwrap();
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let embedder = router_embedder(&state).unwrap();
    let texts = [String::from("first")];
    let Err(EmbedError::Other(text)) = embedder.embedder("embed", caller()).embed(&texts).await
    else {
        panic!("a failed embedding should propagate through the semantic embedder");
    };
    assert!(text.contains("bad input"), "{text}");
    assert!(upstream.finish().unwrap().body.contains("first"));
}

#[tokio::test]
async fn embedding_provider_headers() {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "failed-attempt"),
    ];
    let body = r#"{"error":{"message":"bad input","type":"invalid_request_error"}}"#;
    let upstream = serve(reply("400 Bad Request", &headers, body), Duration::ZERO).unwrap();
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let entries = text_executors(&state, &seam, &completion);
    let args =
        r#"{"model":"openai/text-embedding-3-small","input":"hi","model_info":{"id":"embed-one"}}"#;
    let request = GenericRequest {
        call_type: String::from("aembedding"),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let Err(GenericError::Failed(error)) = entries[1].1.call(request).await else {
        panic!("the executor must forward the provider failure");
    };
    assert_eq!(class_status(&error.cause.class()), Some(400));
    assert_eq!(
        error.response_headers.unwrap().get("x-request-id"),
        Some("failed-attempt")
    );
    assert!(upstream.finish().unwrap().body.contains("hi"));
}
