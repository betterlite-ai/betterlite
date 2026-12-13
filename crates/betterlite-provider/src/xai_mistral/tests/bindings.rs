#![cfg(test)]
use super::*;
use betterlite_test_ports::refused_port::RefusedPort;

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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let sent = server.finish().unwrap();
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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
    let PreparedRequest::XaiMistral(plan) = prepared else {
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

// a literal top-level name that looks like a nested path is not the path the drop names
#[test]
fn search_keeps_a_literal_dotted_parameter_out_of_the_nested_drop() {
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
    let args: serde_json::Value = serde_json::from_slice(
        &crate::xai_mistral::search::kwargs(&chat, "grok", false, &deployment).unwrap(),
    )
    .unwrap();
    let optional = args.get("optional_params").unwrap();
    assert_eq!(
        optional.get("logit_bias.1").unwrap().as_f64(),
        Some(0.5_f64)
    );
}
