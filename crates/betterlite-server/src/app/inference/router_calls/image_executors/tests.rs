#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::{
    answering_upstream, caller, fallback_config, installed, json_map, json_request, object,
    router_calls,
};
use crate::api::image_routes::provider::GENERATE;
use crate::app::inference::router_calls::image_executors::image_executors;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::router_calls::{call_ports, single_calls};
use crate::app::inference::router_completion::proxy_seam;
use crate::app::inference::router_routing::images::image_routing;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rstest::rstest;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn generation_uses_startup_credentials_by_id() {
    let upstream = answering_upstream(r#"{"created":1,"data":[{"url":"answer"}]}"#);
    let config = fallback_config(["openai/dall-e-3"; 2], upstream.address, upstream.address)
        .replacen("deployment-key", "other-key", 1);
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
    let mut held: Vec<_> = (0_u32..256)
        .map(|id| uploads.insert("shared", id))
        .collect();
    assert!(
        held.iter()
            .all(|guard| guard.key.len() <= "shared".len() + 21)
    );
    let last = held.pop().unwrap();
    let removed = last.key.clone();
    assert_eq!(*uploads.get(&removed).unwrap(), 255);
    drop(last);
    assert!(
        held.iter()
            .zip(0_u32..)
            .all(|(guard, id)| *uploads.get(&guard.key).unwrap() == id)
    );
    let missing = uploads.get(&removed).unwrap_err();
    drop(held);
    assert!(uploads.files.lock().unwrap().is_empty());
    assert!(missing.to_string().contains("upload"), "{missing}");
}

struct ObserveGeneration {
    inner: Arc<dyn GenericCallExecutor>,
    observed: Mutex<Vec<(bool, bool)>>,
}

#[async_trait]
impl GenericCallExecutor for ObserveGeneration {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.observed
            .lock()
            .unwrap()
            .push((request.logging.is_some(), request.caller.is_some()));
        self.inner.call(request).await
    }
}

#[rstest]
#[case::retry("num_retries: 1", "x-litellm-attempted-retries")]
#[case::fallback(
    "num_retries: 0\n  fallbacks: [{primary: [backup]}]",
    "x-litellm-attempted-fallbacks"
)]
#[tokio::test]
async fn generation_attempts_retain_the_caller_without_logging_and_count_router_hops(
    #[case] settings: &str,
    #[case] header: &str,
) {
    let headers = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply(
            "500 Failed",
            &headers,
            r#"{"error":{"message":"failed","type":"server_error"}}"#,
        ),
        reply(
            "200 OK",
            &headers,
            r#"{"created":1,"data":[{"url":"answer"}]}"#,
        ),
    ])
    .unwrap();
    let config = fallback_config(
        ["openai/dall-e-3", "openai/dall-e-2"],
        upstream.address,
        upstream.address,
    );
    let (models, _) = config.split_once("router_settings:").unwrap();
    let state = installed(&format!(
        "{models}router_settings:\n  retry_after: 0\n  {settings}\n"
    ));
    let (route, observer) = observed_generation(&state);
    let args = json_map(r#"{"model":"primary","prompt":"paint","litellm_call_id":"caller"}"#);
    let MessagesOutcome::Message { hidden, .. } =
        route.route_call(args, false, None).await.unwrap()
    else {
        panic!("expected a generated image")
    };
    assert_eq!(hidden["additional_headers"][header], 1_i64);
    assert_eq!(*observer.observed.lock().unwrap(), [(false, true); 2]);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

fn observed_generation(
    state: &Arc<ServerState>,
) -> (Arc<dyn MessagesRouting>, Arc<ObserveGeneration>) {
    let seam = proxy_seam(state).unwrap();
    let mut calls = router_calls(state).unwrap();
    let ports = call_ports(state, &seam, &calls.completion).unwrap();
    let (_, entries) = image_executors(state, &seam).unwrap();
    let (name, inner) = entries
        .into_iter()
        .find(|(name, _)| name == GENERATE)
        .unwrap();
    let observer = Arc::new(ObserveGeneration {
        inner,
        observed: Mutex::default(),
    });
    calls.single = single_calls(
        &ports,
        vec![(name, Arc::<ObserveGeneration>::clone(&observer))],
    )
    .unwrap();
    let route = image_routing(GENERATE, &state.shared.router, &calls, &caller()).unwrap();
    (route, observer)
}
