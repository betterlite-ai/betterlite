#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};

use super::{answering_upstream, fallback_config, installed, json_request, object, router_calls};
use crate::app::inference::router_calls::image_executors::image_executors;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::router_completion::proxy_seam;

#[tokio::test]
async fn generation_uses_startup_credentials_by_id() {
    let upstream = answering_upstream(r#"{"created":1,"data":[{"url":"answer"}]}"#);
    let config = fallback_config(
        ["openai/dall-e-2", "openai/dall-e-3"],
        upstream.address,
        upstream.address,
    );
    let state = installed(&config);
    let calls = router_calls(&state).unwrap();
    let request = GenericRequest {
        call_type: "aimage_generation".to_owned(),
        args: json_request(
            r#"{"model":"openai/dall-e-3","model_info":{"id":"backup-one"},"prompt":"blue","litellm_call_id":"caller"}"#,
        ),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Json(Json::Object(body)) = calls.images.call(request).await.unwrap() else {
        panic!("no generated image")
    };
    let hidden = object(body.get("_hidden_params"));
    assert_eq!(hidden["model_id"], Json::Text("backup-one".to_owned()));
    assert_eq!(
        hidden["api_base"],
        Json::Text(format!("http://{}/v1", upstream.address))
    );
    assert_eq!(hidden["litellm_call_id"], Json::Text("caller".to_owned()));
    assert_eq!(
        hidden["litellm_model_name"],
        Json::Text("openai/dall-e-3".to_owned())
    );
    assert!(matches!(hidden["_response_ms"], Json::Number(_)));
    assert!(matches!(hidden["additional_headers"], Json::Object(_)));
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer deployment-key"));
    assert_eq!(
        json_request(&sent.body)["model"],
        Json::Text("dall-e-3".to_owned())
    );
}

#[tokio::test]
async fn edit_requires_a_live_upload() {
    let state = installed(
        "model_list: [{model_name: sketch, model_info: {id: edit}, litellm_params: {model: openai/gpt-image-1, api_key: secret}}]\nrouter_settings: {num_retries: 0}",
    );
    let seam = proxy_seam(&state).unwrap();
    let (_, entries) = image_executors(&state, &seam).unwrap();
    let names: Vec<_> = entries.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["aimage_generation", "aimage_edit"]);
    let calls = router_calls(&state).unwrap();
    let request = GenericRequest {
        call_type: "aimage_edit".to_owned(),
        args: json_request(r#"{"model":"sketch","file":"gone","litellm_call_id":"gone"}"#),
        logging: None,
        caller: None,
    };
    let Err(GenericError::Failed(error)) = calls.generic.generic_call(request).await else {
        panic!("the edit executor must report the missing upload")
    };
    assert_eq!(error.cause.class().metadata().status_code, 500);
    assert!(error.to_string().contains("upload"), "{error}");
}

#[test]
fn concurrent_uploads_with_the_same_call_id_stay_separate() {
    let uploads = UploadHandoff::default();
    let first = uploads.insert("shared", "first");
    let second = uploads.insert("shared", "second");
    assert_eq!(first.key, "shared");
    assert_eq!(*uploads.get(&second.key).unwrap(), "second");
    drop(second);
    assert_eq!(*uploads.get(&first.key).unwrap(), "first");
    drop(first);
    assert!(
        uploads
            .get("shared")
            .unwrap_err()
            .to_string()
            .contains("upload")
    );
}
