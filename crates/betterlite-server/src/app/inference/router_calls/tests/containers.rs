#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};

use super::{EMBED_CONFIG, answering_upstream, installed, json_request, router_calls};

#[tokio::test]
async fn container_generic_uses_the_registered_create_executor() {
    let state = installed(EMBED_CONFIG);
    let calls = router_calls(&state).unwrap();
    let args = json_request(
        r#"{"model":"embed","name":"box","mock_response":{"id":"created","object":"container","created_at":1,"status":"running"}}"#,
    );
    let reply = calls
        .generic
        .generic_call(GenericRequest {
            call_type: String::from("acreate_container"),
            args,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(value)) = reply else {
        panic!("missing container");
    };
    assert_eq!(value["id"], Json::Text(String::from("created")));
}

#[tokio::test]
async fn container_file_table_reaches_the_provider_without_a_model() {
    let upstream = answering_upstream(r#"{"object":"list","data":[],"has_more":false}"#);
    let state = installed(EMBED_CONFIG);
    let calls = router_calls(&state).unwrap();
    let args = json_request(&format!(
        r#"{{"container_id":"native","api_base":"http://{}/v1","limit":2}}"#,
        upstream.address
    ));
    let reply = calls
        .call_types
        .call("alist_container_files", args)
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(page)) = reply else {
        panic!("missing file list");
    };
    assert_eq!(page["data"], Json::List(Vec::new()));
    assert!(
        upstream
            .finish()
            .unwrap()
            .line
            .contains("/v1/containers/native/files?limit=2")
    );
}
