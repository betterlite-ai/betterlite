#![cfg(test)]
use super::*;
use crate::xai_mistral::contract::XaiMistralAuth;
use betterlite_http_fixture::request::Request as RecordedRequest;
use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::TempDir;
use tokio::task::JoinSet;

pub(super) async fn finish_server(server: Serving) -> RecordedRequest {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

// the mapped names, the provider extras and the schema cleanup all reach the wire for a plain Mistral chat
#[test]
fn mistral_chat_maps_parameters_extras_and_nested_tools() {
    let deployment = listed("mistral/up");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"temperature":0.2,"seed":84,"max_tokens":12,"max_completion_tokens":21,"use_xai_oauth":true,"headers":{"x-id":"supplied"},"extra_body":{"x-custom":1,"random_seed":7},"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","$id":"root","properties":{"where":{"type":"object","$id":"nested"}}}}}]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body.get("temperature").unwrap().as_f64(), Some(0.2_f64));
    assert_eq!(body.get("random_seed").unwrap().as_i64(), Some(7_i64));
    assert_eq!(body.get("max_tokens").unwrap().as_i64(), Some(21_i64));
    assert!(!body.contains_key("extra_body"));
    assert_eq!(body.get("x-custom").unwrap().as_i64(), Some(1_i64));
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("use_xai_oauth"));
    let tools = body.get("tools").unwrap().as_array().unwrap();
    let function = tools.first().unwrap().get("function").unwrap();
    let parameters = function.get("parameters").unwrap();
    assert!(parameters.get("$id").is_none(), "{parameters}");
    let nested = parameters.get("properties").unwrap().get("where").unwrap();
    assert!(nested.get("$id").is_none(), "{parameters}");
}

// the deployment key signs the call even when the request opts into the OAuth login
#[tokio::test]
async fn a_configured_key_wins_over_the_oauth_login() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let wire = r#"{"id":"id","model":"grok","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], wire),
        Duration::ZERO,
    )
    .unwrap();
    let mut deployment = listed("xai/grok");
    deployment.api_base = format!("http://{}/v1", server.address);
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let upstream = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    assert!(matches!(upstream, Upstream::Buffered(_)));
    let sent = finish_server(server).await;
    assert!(sent.head.contains("Bearer secret"));
}

// a name the deployment's additional_drop_params lists stops being unsupported
#[test]
fn embedding_drops_a_name_the_deployment_lists() {
    let mut deployment = listed("mistral/vector");
    deployment
        .additional_drop_params
        .push(String::from("dimensions"));
    let operation = embedding("alias", br#"{"model":"alias","input":"a","dimensions":2}"#);
    let PreparedRequest::Embedding(plan) = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap()
    else {
        panic!("expected embedding")
    };
    let body: Object = serde_json::from_slice(&plan.http.body).unwrap();
    assert!(!body.contains_key("dimensions"));
}

#[test]
fn embedding_additional_drop_params_removes_supported_encoding_format() {
    let mut deployment = listed("mistral/vector");
    deployment
        .additional_drop_params
        .push(String::from("encoding_format"));
    let operation = embedding(
        "alias",
        br#"{"model":"alias","input":"a","encoding_format":"base64"}"#,
    );
    let PreparedRequest::Embedding(plan) = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap()
    else {
        panic!("expected an embedding request")
    };
    let body: Object = serde_json::from_slice(&plan.http.body).unwrap();
    assert!(!body.contains_key("encoding_format"));
}

#[test]
fn chat_nested_additional_drop_paths_remove_mapped_fields() {
    let mut deployment = listed("xai/grok");
    deployment
        .additional_drop_params
        .push(String::from("logit_bias.1"));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"logit_bias":{"1":0.5,"2":0.25}}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert!(body["logit_bias"].get("1").is_none());
    assert_eq!(body["logit_bias"]["2"].as_f64(), Some(0.25_f64));
}

#[test]
fn xai_forwards_provider_extras_from_extra_body() {
    let deployment = listed("xai/grok");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"extra_body":{"search_parameters":{"mode":"auto"}}}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["search_parameters"]["mode"], "auto");
}

// LiteLLM reads max_tokens before max_completion_tokens, so the completion limit reaches an xAI call that sends both
#[test]
fn xai_prefers_max_completion_tokens_over_max_tokens() {
    let deployment = listed("xai/grok");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"max_tokens":12,"max_completion_tokens":21}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["max_tokens"].as_i64(), Some(21_i64));
}

#[test]
fn xai_restores_an_explicitly_allowed_openai_parameter() {
    let deployment = listed("xai/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"frequency_penalty":0.4,"allowed_openai_params":["frequency_penalty"]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["frequency_penalty"].as_f64(), Some(0.4_f64));
}

#[test]
fn mistral_restores_an_explicitly_allowed_openai_parameter() {
    let deployment = listed("mistral/up");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"frequency_penalty":0.4,"allowed_openai_params":["frequency_penalty"]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["frequency_penalty"].as_f64(), Some(0.4_f64));
}

#[test]
fn xai_search_still_rejects_an_unsupported_chat_parameter() {
    let deployment = listed("xai/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"stop":["END"]}"#,
        )
        .unwrap(),
    };
    assert!(matches!(
        XaiMistral.prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        ),
        Err(OperationError::Parameters { .. })
    ));
}

#[test]
fn xai_search_removes_an_explicitly_dropped_supported_parameter() {
    let deployment = listed("xai/grok");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"temperature":0.4,"additional_drop_params":["temperature"]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let bridge: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert!(bridge["optional_params"].get("temperature").is_none());
}

// LiteLLM keeps an API base that already ends at the chat endpoint
#[test]
fn a_complete_chat_endpoint_is_not_appended_again() {
    let mut deployment = listed("xai/grok");
    deployment.api_base = String::from("https://example.com/v1/chat/completions");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    assert_eq!(
        plan.chat.http.url.as_str(),
        "https://example.com/v1/chat/completions"
    );
}

// an OAuth login that cannot produce a token is reported as the provider's 401
#[tokio::test]
async fn a_missing_oauth_token_reports_401() {
    let dir = tempfile::tempdir().unwrap();
    let refused = RefusedPort::bind().unwrap();
    let (client, deployment) = oauth_setup(refused.address, dir.path());
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let Err(error) = XaiMistral.execute(&client, &prepared, &deployment).await else {
        panic!("expected an authentication failure")
    };
    let OperationError::Provider { response } = error else {
        panic!("wrong failure: {error}")
    };
    assert_eq!(response.status, 401);
}

// LiteLLM filters every listed name before it deletes the nested paths, so a literal dotted key goes too
#[test]
fn a_literal_dotted_parameter_is_removed_by_the_flat_drop() {
    let mut deployment = listed("xai/grok");
    deployment
        .additional_drop_params
        .push(String::from("logit_bias.1"));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"logit_bias.1":0.5}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert!(!body.contains_key("logit_bias.1"), "{body:?}");
}

// utils.py keeps aws_* and vertex_* kwargs away from a provider that did not ask for them
#[rstest]
#[case::xai("xai/grok")]
#[case::mistral("mistral/up")]
fn chat_credentials_of_other_providers_stay_out_of_the_body(#[case] model: &str) {
    let deployment = listed(model);
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"aws_secret_access_key":"aws-secret","vertex_credentials":"{\"token\":\"v\"}","top_k":5}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["top_k"].as_i64(), Some(5_i64));
    assert!(!body.contains_key("aws_secret_access_key"), "{body:?}");
    assert!(!body.contains_key("vertex_credentials"), "{body:?}");
}

// LiteLLM maps tool_choice before the allowed-name override runs, so the mapped value is not written back
#[test]
fn mistral_keeps_the_mapped_tool_choice_for_an_allowed_name() {
    let deployment = listed("mistral/up");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{}}}}],"tool_choice":"required","allowed_openai_params":["tool_choice"]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body.get("tool_choice").unwrap(), "any");
}

// the override reads the filtered non-default names, so an explicitly dropped name is not restored
#[test]
fn xai_does_not_restore_an_allowed_but_dropped_parameter() {
    let deployment = listed("xai/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"frequency_penalty":0.4,"allowed_openai_params":["frequency_penalty"],"additional_drop_params":["frequency_penalty"]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert!(!body.contains_key("frequency_penalty"), "{body:?}");
}

// the provider extras cannot replace the model the call sent, and a genuine provider name still travels
#[test]
fn xai_extra_body_cannot_override_the_model() {
    let deployment = listed("xai/grok");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"extra_body":{"model":"evil","top_k":5,"search_parameters":{"mode":"auto"}}}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body.get("model").unwrap(), "grok");
    assert_eq!(body.get("top_k").unwrap().as_i64(), Some(5_i64));
    assert_eq!(body["search_parameters"]["mode"], "auto");
}

// a drop of the whole extra_body and a drop of one entry both keep it off the wire
#[rstest]
#[case::whole("extra_body")]
#[case::entry("top_k")]
fn xai_extra_body_respects_the_deployment_drops(#[case] dropped: &str) {
    let mut deployment = listed("xai/grok");
    deployment
        .additional_drop_params
        .push(String::from(dropped));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"extra_body":{"top_k":5}}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert!(!body.contains_key("top_k"));
    assert!(!body.contains_key("extra_body"));
}

// the nested drop path runs while extra_body is still nested, before the transform flattens it
#[test]
fn a_nested_extra_body_drop_runs_before_the_hoist() {
    let mut deployment = listed("xai/grok");
    deployment
        .additional_drop_params
        .push(String::from("extra_body.search_parameters.mode"));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"extra_body":{"search_parameters":{"mode":"auto","max_search_results":3}}}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let search = body.get("search_parameters").unwrap().as_object().unwrap();
    assert!(search.get("mode").is_none(), "{search:?}");
    assert_eq!(
        search.get("max_search_results").unwrap().as_i64(),
        Some(3_i64)
    );
    assert!(!body.contains_key("extra_body"));
}

// LiteLLM reads tags and client_secret itself, so they never become provider extras
#[rstest]
#[case::xai("xai/grok")]
#[case::mistral("mistral/up")]
fn chat_extras_leave_litellm_owned_kwargs_out(#[case] model: &str) {
    let deployment = listed(model);
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"tags":["release"],"client_secret":"do-not-send","top_k":5}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let body: Object = serde_json::from_slice(&plan.chat.http.body).unwrap();
    assert_eq!(body["top_k"].as_i64(), Some(5_i64));
    assert!(!body.contains_key("tags"));
    assert!(!body.contains_key("client_secret"));
}

// main.py lets reasoning_effort through the Responses bridge alongside allowed_openai_params
#[test]
fn search_bridge_carries_the_allowed_reasoning_effort() {
    let deployment = listed("xai/responses/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoning_effort":"high"}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let input = bridge_input(&kwargs).unwrap();
    let optional = serde_json::to_value(&input.optional_params).unwrap();
    assert_eq!(optional.get("reasoning_effort").unwrap(), "high");
}

// main.py moves either reasoning summary alias into reasoning_effort before the Responses bridge reads it
#[rstest]
#[case::snake(
    br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoning_summary":"auto"}"#,
    "auto"
)]
#[case::camel(
    br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoningSummary":"concise"}"#,
    "concise"
)]
#[case::extra_body(
    br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"extra_body":{"reasoning_summary":"detailed"}}"#,
    "detailed"
)]
fn search_bridge_moves_a_reasoning_summary_into_the_effort(
    #[case] wire: &[u8],
    #[case] summary: &str,
) {
    let deployment = listed("xai/responses/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(wire).unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let input = bridge_input(&kwargs).unwrap();
    let optional = serde_json::to_value(&input.optional_params).unwrap();
    assert_eq!(
        optional["reasoning_effort"]["summary"], summary,
        "{optional}"
    );
    assert!(optional.get("reasoning_summary").is_none(), "{optional}");
    assert!(optional.get("reasoningSummary").is_none(), "{optional}");
    assert!(
        optional["extra_body"].get("reasoning_summary").is_none(),
        "{optional}"
    );
}

// a scalar effort the caller sent stays as the effort field beside the summary
#[test]
fn search_bridge_keeps_the_effort_beside_the_summary() {
    let deployment = listed("xai/responses/grok-4");
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoning_effort":"low","reasoning_summary":"auto"}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let input = bridge_input(&kwargs).unwrap();
    let optional = serde_json::to_value(&input.optional_params).unwrap();
    assert_eq!(optional["reasoning_effort"]["effort"], "low", "{optional}");
    assert_eq!(
        optional["reasoning_effort"]["summary"], "auto",
        "{optional}"
    );
}

// the bridge reads the mapped options, so a nested drop path applies to the tools it sends
#[test]
fn search_bridge_applies_the_nested_drop_to_the_mapped_tools() {
    let mut deployment = listed("xai/responses/grok-4");
    deployment
        .additional_drop_params
        .push(String::from("tools[0].function.parameters.properties.q"));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"q":{"type":"string"},"r":{"type":"string"}}}}}]}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let input = bridge_input(&kwargs).unwrap();
    let optional = serde_json::to_value(&input.optional_params).unwrap();
    let properties = &optional["tools"][0]["function"]["parameters"]["properties"];
    assert!(properties.get("q").is_none(), "{properties}");
    assert!(properties.get("r").is_some(), "{properties}");
}

// under drop_params an unsupported name never reaches the bridge, while a supported one still does
#[test]
fn search_bridge_drops_an_unsupported_name_under_drop_params() {
    let mut deployment = listed("xai/responses/grok-4");
    deployment.global_drop_params = true;
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"stop":["END"],"temperature":0.3}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    let kwargs = serde_json::from_slice(&plan.chat.http.body).unwrap();
    let input = bridge_input(&kwargs).unwrap();
    let optional = serde_json::to_value(&input.optional_params).unwrap();
    assert!(optional.get("stop").is_none(), "{optional}");
    assert_eq!(optional["temperature"].as_f64(), Some(0.3_f64));
}

struct UrlUserinfoOauth {
    _dir: TempDir,
    client: Arc<ProxiedClient>,
    deployment: Deployment,
    prepared: PreparedRequest,
    server: Serving,
}

fn url_userinfo_oauth() -> UrlUserinfoOauth {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("auth.json"),
        br#"{"access_token":"stored","expires_at":4102444800}"#,
    )
    .unwrap();
    let wire = r#"{"id":"id","model":"grok","object":"chat.completion","created":42,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], wire),
        Duration::ZERO,
    )
    .unwrap();
    let (client, mut deployment) = oauth_setup(server.address, dir.path());
    deployment.authorization = Some(SecretString::from(String::from("Basic dXNlcjpwYXNz")));
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    UrlUserinfoOauth {
        _dir: dir,
        client,
        deployment,
        prepared,
        server,
    }
}

// a URL userinfo header is not a provider API key, so the login still signs the call
#[tokio::test]
async fn url_userinfo_oauth_sends_the_login_bearer() {
    let fixture = url_userinfo_oauth();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = &fixture.prepared else {
        panic!("wrong provider")
    };
    assert_eq!(plan.auth, XaiMistralAuth::OAuth);
    let upstream = XaiMistral
        .execute(&fixture.client, &fixture.prepared, &fixture.deployment)
        .await
        .unwrap();
    assert!(matches!(upstream, Upstream::Buffered(_)));
    let sent = finish_server(fixture.server).await;
    assert!(sent.head.contains("Bearer stored"));
    assert!(!sent.head.contains("Basic "));
}

// the xAI login signs only xAI calls, never a Mistral one that asks for it
#[test]
fn mistral_never_takes_the_xai_login() {
    let mut deployment = listed("mistral/up");
    deployment.api_key = None;
    let chat = ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"use_xai_oauth":true}"#,
        )
        .unwrap(),
    };
    let prepared = XaiMistral
        .prepare(
            &OperationRequest::Chat(Box::new(chat)),
            &deployment,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("wrong provider")
    };
    assert_ne!(plan.auth, XaiMistralAuth::OAuth);
}

#[rstest]
#[case::top_level(
    br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoning_effort":"high","reasoning_summary":"auto"}"#
)]
#[case::extra_body(
    br#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"reasoning_effort":"high","extra_body":{"reasoningSummary":"auto"}}"#
)]
#[tokio::test]
async fn search_summary_recovers_the_original_effort(#[case] wire: &[u8]) {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            SEARCH_REPLY,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (client, mut deployment) = search_setup(server.address);
    deployment
        .additional_drop_params
        .push(String::from("reasoning_effort"));
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(wire).unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let answer = XaiMistral
        .execute(&client, &prepared, &deployment)
        .await
        .unwrap();
    XaiMistral.decode(&prepared, answer).unwrap();
    let sent = finish_server(server).await;
    assert!(sent.line.starts_with("POST /v1/responses "));
    let fields: Object = serde_json::from_str(&sent.body).unwrap();
    let reasoning = fields.get("reasoning").unwrap().as_object().unwrap();
    assert_eq!(reasoning.len(), 2);
    assert_eq!(reasoning.get("effort").unwrap(), "high");
    assert_eq!(reasoning.get("summary").unwrap(), "auto");
}

fn xai_usage_reply(prepared: &PreparedRequest, usage: &str) -> AiohttpChatResponse {
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: format!(
            r#"{{"id":"id","model":"grok","object":"chat.completion","created":42,"choices":[{{"index":0,"message":{{"role":"assistant","content":"hello"}},"finish_reason":"stop"}}],"usage":{usage}}}"#
        )
        .into_bytes(),
    };
    let OperationResult::Chat(ChatCompletion::AiohttpOpenAi(reply)) = XaiMistral
        .decode(prepared, Upstream::Buffered(raw))
        .unwrap()
    else {
        panic!("not a chat completion")
    };
    *reply
}

#[test]
fn xai_usage_keeps_the_reported_cost_fields() {
    let deployment = listed("xai/grok");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .unwrap(),
    }));
    let prepared = XaiMistral
        .prepare(&operation, &deployment, &catalog())
        .unwrap();
    let restated = xai_usage_reply(
        &prepared,
        r#"{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3,"cost":0.5,"cost_in_usd_ticks":100000,"server_side_tool_usage_details":{"web_search_calls":2}}"#,
    );
    // the ticks restate cost, so the provider's own cost number never reaches the client
    assert_eq!(restated.usage.passthrough["cost"].to_string(), "0.00001");
    assert_eq!(
        restated.usage.passthrough["cost_in_usd_ticks"].to_string(),
        "100000"
    );
    assert_eq!(
        restated.usage.passthrough["server_side_tool_usage_details"].to_string(),
        r#"{"web_search_calls":2}"#
    );
    let reported = xai_usage_reply(
        &prepared,
        r#"{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3,"cost":0.5}"#,
    );
    assert_eq!(reported.usage.passthrough["cost"].to_string(), "0.5");
    assert!(!reported.usage.passthrough.contains_key("cost_in_usd_ticks"));
    let bare = xai_usage_reply(
        &prepared,
        r#"{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}"#,
    );
    assert!(!bare.usage.passthrough.contains_key("cost"));
}
