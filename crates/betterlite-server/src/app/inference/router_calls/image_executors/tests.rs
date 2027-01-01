#![cfg(test)]

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::{
    answering_upstream, caller, fallback_config, installed, json_map, json_request, object,
    router_calls,
};
use crate::api::image_routes::provider::{EDIT, GENERATE};
use crate::app::inference::router_calls::image_executors::image_executors;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::router_calls::{
    attempt_logging, cache_executor, call_ports, single_calls,
};
use crate::app::inference::router_completion::proxy_seam;
use crate::app::inference::router_routing::images::image_routing;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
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
    assert!(!hidden.contains_key("litellm_overhead_time_ms"));
    assert!(matches!(hidden["additional_headers"], Json::Object(_)));
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(head.contains("authorization: bearer deployment-key"));
    assert_eq!(
        json_request(&sent.body)["model"],
        Json::Text("dall-e-3".to_owned())
    );
}

#[rstest]
#[case::azure("azure/dall-e-3", "api_version: '2024-02-01'")]
#[case::bedrock("bedrock/amazon.titan-image-generator-v1", "")]
#[tokio::test]
async fn generation_failure_keeps_the_provider_headers(#[case] model: &str, #[case] extra: &str) {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "failed-attempt"),
    ];
    let body = r#"{"error":{"message":"bad image","type":"invalid_request_error"}}"#;
    let upstream = serve_each(vec![reply("400 Bad Request", &headers, body)]).unwrap();
    let state = installed(&format!(
        "model_list:
  - model_name: drawings
    model_info: {{id: image-one}}
    litellm_params:
      model: {model}
      api_base: http://{}
      api_key: deployment-key
      {extra}",
        upstream.address
    ));
    let calls = router_calls(&state).unwrap();
    let request = GenericRequest {
        call_type: GENERATE.to_owned(),
        args: json_request(&format!(
            r#"{{"model":"{model}","model_info":{{"id":"image-one"}},"prompt":"blue","size":"1024x1024","n":1}}"#
        )),
        logging: None,
        caller: None,
    };
    let Err(GenericError::Failed(error)) = calls.images.call(request).await else {
        panic!("the provider rejected the generation");
    };
    let received = error.response_headers.unwrap();
    assert_eq!(received.get("x-request-id"), Some("failed-attempt"));
    assert_eq!(upstream.finish().unwrap().len(), 1);
}

#[tokio::test]
async fn edit_requires_a_live_upload() {
    let state = installed(
        "model_list: [{model_name: sketch, model_info: {id: edit}, litellm_params: {model: openai/gpt-image-1, api_key: secret}}]\nrouter_settings: {num_retries: 0}",
    );
    let seam = proxy_seam(&state).unwrap();
    let attempts = attempt_logging(&state, &seam).unwrap();
    let (_, picker) = cache_executor(&state, &seam);
    let (_, entries) = image_executors(&state, &seam, &attempts, picker).unwrap();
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
    let attempts = attempt_logging(state, &seam).unwrap();
    let (_, picker) = cache_executor(state, &seam);
    let (_, entries) = image_executors(state, &seam, &attempts, picker).unwrap();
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
    let route = image_routing(GENERATE, state, &calls, &caller(), Arc::new(Echo)).unwrap();
    (route, observer)
}

struct Echo;

#[async_trait]
impl MessagesDispatch for Echo {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Ok(MessagesOutcome::Message {
            body: data,
            hidden: JsonMap::new(),
        })
    }
}

#[rstest]
#[case::generation(GENERATE, "a2a/artist")]
#[case::edit(EDIT, "a2a/agent-1")]
#[tokio::test]
async fn allowed_image_agent_passes_its_url_to_the_direct_dispatcher(
    #[case] route_type: &'static str,
    #[case] model: &str,
) {
    let state = installed(
        "model_list: [{model_name: sketch, litellm_params: {model: openai/gpt-image-1, api_key: secret}}]",
    );
    let wire = r#"{"agent_id":"agent-1","agent_name":"artist","agent_card_params":{"url":"https://artist.example/a2a"}}"#;
    let agent: AgentResponse = serde_json::from_str(wire).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let calls = router_calls(&state).unwrap();
    let route = image_routing(route_type, &state, &calls, &caller(), Arc::new(Echo)).unwrap();
    let data = json_map(&format!(r#"{{"model":"{model}","prompt":"paint"}}"#));
    let Some(Ok(MessagesOutcome::Message { body, .. })) = route.a2a_agent(data).await else {
        panic!("the allowed image agent did not reach direct dispatch")
    };
    assert_eq!(body["api_base"], "https://artist.example/a2a");
    assert_eq!(body["model"], model);
    assert_eq!(body["prompt"], "paint");
}
