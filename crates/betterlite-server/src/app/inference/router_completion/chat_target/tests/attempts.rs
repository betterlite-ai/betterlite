use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatResult, TextCallMode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_provider::bedrock_dispatch::runtime::identity;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use futures_util::TryStreamExt as _;
use rstest::rstest;
use uuid::Uuid;

use super::{
    ANSWER, FAILURE, answering, assert_bearer, attempt, delivery, failed_payload, installed,
    provider_error, target,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::startup_ids;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::state::ServerState;

#[test]
fn bedrock_tls_policies_have_distinct_runtime_indices_and_clients() {
    let yaml = "model_list:
  - model_name: aws
    litellm_params: {model: bedrock/m, aws_region_name: us-east-1, ssl_verify: true}
  - model_name: aws
    litellm_params: {model: bedrock/m, aws_region_name: us-east-1, ssl_verify: false}";
    let state = state_from(yaml, &BTreeMap::new());
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    let ids = &runtime.bedrock.as_ref().unwrap().ids;
    let first = &state.executor.deployments[0].model_id;
    let second = &state.executor.deployments[1].model_id;
    assert_ne!(first, second);
    assert_eq!(identity(ids, Some(first)), Some(0));
    assert_eq!(identity(ids, Some(second)), Some(1));
    let clients = &state.executor.client.deployments;
    let verified = clients.get(first).unwrap();
    let unverified = clients.get(second).unwrap();
    assert!(!Arc::ptr_eq(&verified.deployments, &unverified.deployments));
}

#[rstest]
#[case::different_group("other", "openai/gpt-4o", false)]
#[case::different_model("chat", "openai/gpt-4o-mini", false)]
#[case::database_row("chat", "openai/gpt-4o", true)]
fn unrelated_catalog_rows_do_not_inherit_startup_timeouts(
    #[case] group: &str,
    #[case] model: &str,
    #[case] database: bool,
) {
    let yaml = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o}\n";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = state.shared.router.get().unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    let row = &mut catalog.models[0];
    row.model_name = group.to_owned();
    row.litellm_params
        .insert("model".to_owned(), Json::Text(model.to_owned()));
    row.model_info
        .insert("db_model".to_owned(), Json::Bool(database));
    let aliases = startup_ids(&state.config);
    assert!(installed_rows(&state.config, &catalog, &aliases).is_empty());
}

#[tokio::test]
async fn file_mapping_and_dispatch_use_the_same_generated_id() {
    let upstream = answering();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, api_key: k, ssl_verify: false, api_base: 'http://{}/v1'}}\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let chat = target(&state);
    let id = &state.executor.deployments[0].model_id;
    let request = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","model_info":{{"id":"{id}"}},
        "model_file_id_mapping":{{"file-1":{{"{id}":"provider-file"}}}},
        "messages":[{{"role":"user","content":[{{"type":"file","file":{{"file_id":"file-1"}}}}]}}]}}"#
    )).unwrap();
    chat.call(request, None).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains(r#""file_id":"provider-file""#));
    assert!(!sent.body.contains("file-1"));
}

#[rstest]
#[case::absent("")]
#[case::null(r#","model_info":null"#)]
#[case::no_id(r#","model_info":{"base_model":"gpt-4o"}"#)]
#[case::null_id(r#","model_info":{"id":null}"#)]
#[tokio::test]
async fn direct_call_keeps_the_file_id_without_model_info(#[case] extra: &str) {
    let upstream = answering();
    let mut state = state_from("model_list: []\n", &BTreeMap::new());
    let server = Arc::get_mut(&mut state).unwrap();
    Arc::get_mut(&mut server.executor).unwrap().next_id = Uuid::nil;
    let chat = target(&state);
    let mut request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"direct-key",
        "messages":[{{"role":"user","content":[{{"type":"file","file":{{"file_id":"file-1"}}}}]}}]{extra}}}"#,
        upstream.address
    ))
    .unwrap();
    let id = chat.picker.pick(&request).unwrap().model_id;
    let deployments = RequestMap::from([
        (id, Json::Text("provider-file".to_owned())),
        (
            Uuid::nil().to_string(),
            Json::Text("dispatch-file".to_owned()),
        ),
    ]);
    let files = RequestMap::from([("file-1".to_owned(), Json::Object(deployments))]);
    request.insert("model_file_id_mapping".to_owned(), Json::Object(files));
    let handle = logging(0.0);
    let earlier = serde_json::from_str(r#"{"id":"previous"}"#).unwrap();
    handle
        .state
        .lock()
        .unwrap()
        .litellm_params
        .insert("model_info".to_owned(), earlier);
    let expected = request.get("model_info").cloned().unwrap_or(Json::Null);
    chat.call(request, Some(&handle)).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains(r#""file_id":"file-1""#));
    assert!(!sent.body.contains("provider-file"));
    assert!(!sent.body.contains("dispatch-file"));
    let logged = handle.state.lock().unwrap();
    assert_eq!(logged.litellm_params.get("model_info"), Some(&expected));
}

async fn gigachat_state() -> Arc<ServerState> {
    let environment = BTreeMap::from([("GIGACHAT_ACCESS_TOKEN".to_owned(), "fixture".to_owned())]);
    let source = "model_list:\n  - model_name: private\n    model_info: {id: direct-gigachat}\n    litellm_params: {model: openai/other, mock_response: private}";
    let state = state_from(source, &environment);
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(environment);
    state
}

fn image_request(base: String) -> RequestMap {
    let mut request: RequestMap = serde_json::from_str(
        r#"{"model":"gigachat/GigaChat-2","timeout":3,"messages":[{"role":"user","content":[
        {"type":"text","text":"Describe this image"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj"}}]}]}"#,
    )
    .unwrap();
    request.insert("api_base".to_owned(), Json::Text(base));
    request
}

#[rstest]
#[case::same_model("GigaChat-2", false)]
#[case::another_model("GigaChat-2-Pro", false)]
#[case::stream("GigaChat-2", true)]
#[tokio::test]
async fn direct_gigachat_reuses_the_uploaded_image(#[case] model: &str, #[case] stream: bool) {
    let headers = [("content-type", "application/json")];
    let upload = reply("200 OK", &headers, r#"{"id":"image-1"}"#);
    let answer = reply("200 OK", &headers, ANSWER);
    let last = if stream {
        let chunk = r#"data: {"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],"created":7,"model":"GigaChat-2"}"#;
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            &format!("{chunk}\n\ndata: [DONE]\n\n"),
        )
    } else {
        answer.clone()
    };
    let upstream = serve_each(vec![upload, answer, last]).unwrap();
    let state = gigachat_state().await;
    let chat = target(&state);
    let mut request = image_request(format!("http://{}/api/v1", upstream.address));
    chat.call(request.clone(), None).await.unwrap();
    request.insert("model".to_owned(), Json::Text(format!("gigachat/{model}")));
    request.insert("stream".to_owned(), Json::Bool(stream));
    let result = chat.call(request, None).await.unwrap();
    assert_eq!(matches!(result, CallOutcome::ChatStream(_)), stream);
    let sent = upstream.finish().unwrap();
    let [file, first, second] = sent.as_slice() else {
        panic!("expected one upload and two chat requests");
    };
    assert_eq!(file.line, "POST /api/v1/files HTTP/1.1");
    assert_eq!(first.line, "POST /api/v1/chat/completions HTTP/1.1");
    assert_eq!(second.line, first.line);
    assert!(first.body.contains(r#""attachments":["image-1"]"#));
    assert!(second.body.contains(r#""attachments":["image-1"]"#));
}

#[rstest]
#[case::base("api_base")]
#[case::key("api_key")]
#[case::rotated_token("GIGACHAT_ACCESS_TOKEN")]
#[case::rotated_credentials("GIGACHAT_CREDENTIALS")]
#[tokio::test]
async fn direct_gigachat_scopes_file_ids_to_endpoint_and_credentials(#[case] changed: &str) {
    let headers = [("content-type", "application/json")];
    let upload = reply("200 OK", &headers, r#"{"id":"image-1"}"#);
    let next = reply("200 OK", &headers, r#"{"id":"image-2"}"#);
    let answer = reply("200 OK", &headers, ANSWER);
    let upstream = serve_each(vec![upload, answer.clone(), next, answer]).unwrap();
    let state = gigachat_state().await;
    let chat = target(&state);
    let mut request = image_request(format!("http://{}/api/v1", upstream.address));
    chat.call(request.clone(), None).await.unwrap();
    if changed.starts_with("GIGACHAT_") {
        let mut live = state.shared.live_secrets.environment.lock().await;
        live.insert(changed.to_owned(), "rotated".to_owned());
    } else {
        let value = if changed == "api_base" {
            format!("http://{}/other/v1", upstream.address)
        } else {
            "caller-key".to_owned()
        };
        request.insert(changed.to_owned(), Json::Text(value));
    }
    chat.call(request, None).await.unwrap();
    let sent = upstream.finish().unwrap();
    let [first, before, second, after] = sent.as_slice() else {
        panic!("each credential and endpoint pair needs its own upload");
    };
    assert_eq!(first.line, "POST /api/v1/files HTTP/1.1");
    assert!(second.line.ends_with("/files HTTP/1.1"));
    assert!(before.body.contains(r#""attachments":["image-1"]"#));
    assert!(after.body.contains(r#""attachments":["image-2"]"#));
}

#[tokio::test]
async fn direct_dispatch_bypasses_a_mock_with_the_generated_id() {
    let upstream = answering();
    let mut request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"direct-key"}}"#,
        upstream.address
    ))
    .unwrap();
    let id = generate_model_id("openai/gpt-4o", &request);
    let yaml = format!(
        "model_list:\n  - model_name: private\n    model_info: {{id: '{id}'}}\n    litellm_params: {{model: openai/other, mock_response: private}}"
    );
    let state = state_from(&yaml, &BTreeMap::new());
    assert!(state.executor.mock.responses.contains_key(&id));
    let chat = target(&state);
    let messages = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    request.insert("messages".to_owned(), messages);
    assert_eq!(chat.picker.pick(&request).unwrap().model_id, id);
    chat.call(request, None).await.unwrap();
    assert_bearer(upstream, "direct-key");
}

#[rstest]
#[case::stream_timeout(true, r#","stream":true,"timeout":5,"stream_timeout":0.1"#)]
#[case::blocking_timeout(false, r#","timeout":0.1"#)]
#[case::request_timeout(false, r#","request_timeout":0.1,"stream_timeout":5"#)]
#[tokio::test]
async fn merged_timeout_before_headers_keeps_the_attempt_provider(
    #[case] streaming: bool,
    #[case] options: &str,
) {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let state = installed(upstream.address);
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let leg = if streaming {
        &router.parts.async_target
    } else {
        &router.parts.sync_target
    };
    let request = attempt(&format!(r#","model_info":{{"id":"dep-one"}}{options}"#));
    let error = leg.call(request, Some(&handle)).await.unwrap_err();
    assert_eq!(error.class.metadata().status_code, 408);
    assert!(error.response_headers.is_none());
    assert_bearer(upstream, "startup-key");
    let failed = failed_payload(&handle.state.lock().unwrap());
    let info = failed.error_information.unwrap();
    assert_eq!(info.llm_provider.flatten().as_deref(), Some("openai"));
}

#[rstest]
#[case::before_resolution(true)]
#[case::after_preparation(false)]
#[tokio::test]
async fn stream_retry_clears_the_previous_opt_out_and_provider(#[case] early: bool) {
    let upstream = provider_error("500 Internal Server Error", FAILURE);
    let state = installed(upstream.address);
    let seen = delivery(&state);
    let chat = target(&state);
    let handle = logging(0.0);
    handle.state.lock().unwrap().stream = Some(true);
    let prepared = r#","model_info":{"id":"dep-one"},"stream":true"#;
    let unresolved = r#","model_info":{"id":"unknown"},"api_base":"invalid","stream":true"#;
    let (first, second) = if early {
        (prepared, unresolved)
    } else {
        (unresolved, prepared)
    };
    let private = attempt(&format!(
        r#"{first},"no-log":true,"proxy_server_request":{{"body":{{"user":"earlier"}}}}"#
    ));
    let first_error = chat.call(private, Some(&handle)).await.unwrap_err();
    assert!(seen.asynchronous.lock().unwrap().is_empty());
    let second_error = chat.call(attempt(second), Some(&handle)).await.unwrap_err();
    let upstream_error = if early { first_error } else { second_error };
    assert_eq!(upstream_error.class.metadata().status_code, 500);
    assert_bearer(upstream, "startup-key");
    let events = seen.asynchronous.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].end_user, None);
    let info = events[0].error_information.as_ref().unwrap();
    let provider = info.llm_provider.as_ref().and_then(Option::as_deref);
    assert_eq!(provider == Some("openai"), !early);
}

#[tokio::test]
async fn proxy_user_and_agent_reach_failure_callbacks_without_request_secrets() {
    let upstream = provider_error("500 Internal Server Error", FAILURE);
    let state = installed(upstream.address);
    let seen = delivery(&state);
    let handle = logging(0.0);
    let request = attempt(
        r#","model_info":{"id":"dep-one"},"proxy_server_request":{
        "body":{"user":"fallback","api_key":"sensitive"},
        "headers":{"user-agent":"widget/3","authorization":"Bearer sensitive"}}"#,
    );
    target(&state)
        .call(request, Some(&handle))
        .await
        .unwrap_err();
    assert_bearer(upstream, "startup-key");
    let events = seen.asynchronous.lock().unwrap();
    assert_eq!(events[0].end_user.as_deref(), Some("fallback"));
    let tags = &events[0].request_tags;
    assert!(tags.contains(&Json::Text("User-Agent: widget".to_owned())));
    assert!(tags.contains(&Json::Text("User-Agent: widget/3".to_owned())));
    let logged = handle.state.lock().unwrap();
    let encoded = serde_json::to_string(&logged.litellm_params).unwrap();
    assert!(!encoded.contains("sensitive"));
}

#[tokio::test]
async fn stream_prepares_controls_and_uses_the_startup_mock() {
    let yaml = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, mock_response: hi}\n";
    let state = state_from(yaml, &BTreeMap::new());
    let gateway = state.chat_calls().unwrap();
    let deployment = state.executor.deployments[0].clone();
    let chat = ChatRequest::parse(
        br#"{"model":"chat","messages":[],"stream":true,"stream_chunk_size":7}"#,
    )
    .unwrap();
    let control = gateway.prepare(&chat).unwrap();
    assert_eq!(control.stream_chunk_size, Some(7));
    let input = ChatCallInput {
        deployment,
        request: &chat,
        logging: None,
    };
    let answer = gateway.stream(input, control).await.unwrap();
    let chunks: Vec<_> = answer.body.try_collect().await.unwrap();
    let frames = String::from_utf8(chunks.concat()).unwrap();
    assert!(frames.contains("hi"));
    assert!(frames.contains("[DONE]"));
}

#[tokio::test]
async fn text_deployment_keeps_its_gateway_endpoint() {
    let body = r#"{"id":"cmpl-1","object":"text_completion","created":7,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"hello","finish_reason":"stop","logprobs":null}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], body);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: text-completion-openai/gpt-3.5-turbo-instruct, api_key: k, api_base: 'http://{}/v1'}}\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let gateway = state.chat_calls().unwrap();
    let deployment = state.executor.deployments[0].clone();
    let ChatEndpoint::Text { convert } = gateway.endpoint(&deployment) else {
        panic!("the deployment must address the text endpoint");
    };
    let chat =
        ChatRequest::parse(br#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    let input = ChatCallInput {
        deployment,
        request: &chat,
        logging: None,
    };
    let result = gateway
        .text(input, TextCallMode::Buffered { convert })
        .await
        .unwrap();
    let ChatResult::Completion(answer) = result else {
        panic!("a buffered text call should return the converted completion");
    };
    assert!(String::from_utf8(answer.body).unwrap().contains("hello"));
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/completions HTTP/1.1"
    );
}
