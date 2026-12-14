#![cfg(test)]
use super::super::{
    BedrockChat, BedrockChatPrepared, BedrockChatResult, Globals,
    runtime::{BedrockRuntime, Sources, deployment_id, identity, metadata_policy, user_urls},
    transform::Inputs,
    wire,
};
use super::catalog;
use super::requests::with_params;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::{ChatOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::invoke_events::DecoderClock;
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::claude_platform_inputs::PlatformInputs;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply as answer;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

const CONFIG: &str = "
litellm_settings:
  user_url_allowed_hosts: ['127.0.0.1']
model_list:
  - model_name: first
    litellm_params:
      model: bedrock/chat_completions/test
      aws_access_key_id: first-access
      aws_secret_access_key: secret-one
      aws_session_token: first-token
      aws_region_name: us-east-1
  - model_name: first
    litellm_params:
      model: bedrock/chat_completions/test
      aws_access_key_id: second-access
      aws_secret_access_key: secret-two
      aws_session_token: second-token
      aws_region_name: us-west-2
";

pub(super) fn deployment() -> Deployment {
    let environment = BTreeMap::from([
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
        (
            "ANTHROPIC_AWS_WORKSPACE_ID".to_owned(),
            "workspace".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(CONFIG)
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let credentials = AwsCredentialChain::from_environment(
        environment,
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .unwrap();
    let mut shared =
        AnthropicRuntime::new(&config, &client, Arc::new(ModelCatalog::default())).unwrap();
    install(&mut shared, config, client, credentials);
    let mut inputs = Deployment::from_params(
        serde_json::from_str(
            r#"{"model":"chat_completions/test","api_base":"https://upstream.example"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    inputs.model_id = Some("one".to_owned());
    inputs.anthropic = Some(Arc::new(shared));
    inputs
}

fn install(
    shared: &mut AnthropicRuntime,
    config: Config,
    client: ProxiedClient,
    credentials: AwsCredentialChain,
) {
    let urls = user_urls(&config);
    let sections = config.sections;
    shared.bedrock = Some(BedrockRuntime {
        environment: BTreeMap::new(),
        catalog: catalog(),
        sources: Sources {
            clock: DecoderClock {
                next_id: Uuid::nil,
                now: || 0,
            },
            now: || UNIX_EPOCH,
        },
        policy: metadata_policy(&config.litellm_settings.bedrock_metadata_fields),
        drops: sections.drop_params,
        ids: vec!["one".to_owned(), "two".to_owned()],
        settings: sections.bedrock_settings,
        endpoints: sections.bedrock_aws_endpoints,
        legacy: sections.bedrock_legacy_models,
        invoke: sections.bedrock_invoke_request,
        converse: sections.bedrock_converse_messages,
        platform: sections.claude_platform_inputs,
        credentials,
        remote: RemoteImage {
            client,
            urls,
            deadline: TRANSPORT_LIMITS.read_timeout,
            max_download_size_mb: 1.0,
        },
        globals: Globals::default(),
    });
}

pub(super) fn prepare(inputs: &Deployment, stream: bool) -> PreparedRequest {
    let source = br#"{"model":"client","messages":[{"role":"user","content":"hello"}],"additional_drop_params":["top_k"],"top_k":3,"max_tokens":5}"#;
    let mut request = ChatRequest::parse(source).unwrap();
    request.passthrough.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(r#"{"x-test":"kept"}"#).unwrap(),
    );
    let chat = Box::new(ChatOperation {
        request,
        model: inputs.model.clone(),
        control: ControlOptions::default(),
    });
    let operation = if stream {
        OperationRequest::Stream(chat)
    } else {
        OperationRequest::Chat(chat)
    };
    BedrockChat::Runtime
        .prepare(&operation, inputs, &catalog())
        .unwrap()
}

async fn signed(inputs: &Deployment, stream: bool) -> (String, HeaderMap, ParamMap) {
    let prepared = prepare(inputs, stream);
    signed_call(inputs, prepared).await
}

pub(super) async fn signed_call(
    inputs: &Deployment,
    prepared: PreparedRequest,
) -> (String, HeaderMap, ParamMap) {
    let debug = format!("{prepared:?}");
    assert!(debug.contains("route"));
    assert!(!debug.contains("secret-"));
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepared else {
        panic!("expected a Bedrock chat call")
    };
    let (shared, runtime, index) = inputs.bedrock().unwrap();
    let request = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call: &inner.completion,
        deployment: inputs,
    };
    let signed = wire::request(shared, &request).await.unwrap().request;
    let body = serde_json::from_slice(&signed.body).unwrap();
    let outbound = wire::http(signed, inputs.timeout).unwrap();
    let headers = outbound.http.headers;
    assert!(!format!("{headers:?}").contains("first-access"));
    (outbound.http.url.to_string(), headers, body)
}

#[tokio::test]
async fn bedrock_provider_credential_identity_isolation() {
    let mut inputs = deployment();
    let (_, first, _) = signed(&inputs, false).await;
    inputs.model_id = Some("two".to_owned());
    let (_, second, _) = signed(&inputs, false).await;
    let first_auth = first.get("authorization").unwrap().to_str().unwrap();
    let second_auth = second.get("authorization").unwrap().to_str().unwrap();
    assert!(first_auth.contains("Credential=first-access/"));
    assert!(first_auth.contains("/us-east-1/bedrock/"));
    assert!(second_auth.contains("Credential=second-access/"));
    assert!(second_auth.contains("/us-west-2/bedrock/"));
    assert_eq!(first.get("x-amz-security-token").unwrap(), "first-token");
    assert_eq!(second.get("x-amz-security-token").unwrap(), "second-token");
    inputs.model_id = Some("one".to_owned());
    let (_, again, _) = signed(&inputs, false).await;
    assert_eq!(again.get("x-amz-security-token").unwrap(), "first-token");
    assert_eq!(
        identity(&["one".to_owned(), "one".to_owned()], Some("one")),
        None
    );
    assert_eq!(identity(&[], Some("unknown")), None);
}

#[rstest]
#[case::invoke("openai/test", "model/test/invoke-with-response-stream", None)]
#[case::runtime("chat_completions/test", "openai/v1/chat/completions", Some(true))]
#[case::converse("converse/test", "model/test/converse-stream", None)]
#[tokio::test]
async fn transforms(#[case] model: &str, #[case] suffix: &str, #[case] stream: Option<bool>) {
    let mut inputs = deployment();
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = model.to_owned();
    let (url, headers, body) = signed(&inputs, true).await;
    assert_eq!(url, format!("https://upstream.example/{suffix}"));
    assert_eq!(headers.get("x-test").unwrap(), "kept");
    assert_eq!(headers.get("authorization").unwrap(), "Bearer trusted");
    assert_eq!(body.get("stream"), stream.map(ParamValue::Bool).as_ref());
    assert!(body.contains_key("messages"));
    assert!(!body.contains_key("top_k"));
}

#[tokio::main(flavor = "current_thread")]
pub(super) async fn http_dispatch() {
    successful_dispatch().await;
    mapped_provider_error().await;
}

async fn successful_dispatch() {
    let body = r#"{"id":"chatcmpl-answer","model":"test","created":1,"object":"chat.completion","choices":[]}"#;
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    let request = serving.finish().unwrap();
    signed_request(&request);
    let result = adapter.decode(&prepared, upstream).unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) = result else {
        panic!("missing runtime response")
    };
    let chat: ParamMap = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        chat.get("id"),
        Some(&ParamValue::Text("chatcmpl-answer".to_owned()))
    );
    assert_eq!(
        chat.get("model"),
        Some(&ParamValue::Text("client".to_owned()))
    );
}

async fn mantle_response(body: &str, params: &str) -> ParamMap {
    let serving = serve(answer("200 OK", &[], body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}/v1", serving.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    inputs.model = "openai.gpt-oss-20b".to_owned();
    let adapter = BedrockChat::Mantle;
    let prepared = with_params(&inputs, params, adapter, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    serving.finish().unwrap();
    let OperationResult::BedrockChat(BedrockChatResult::Complete(bytes)) =
        adapter.decode(&prepared, upstream).unwrap()
    else {
        panic!("missing Mantle response")
    };
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn buffered_mantle_reply() {
    let body = r#"{"id":"chatcmpl-m","created":1,"model":"upstream","choices":[
        {"index":0,"message":{"role":"assistant","content":"hello","refusal":null},"finish_reason":"stop","logprobs":null},
        {"index":1,"message":{"role":"assistant","content":"no","refusal":"declined","reasoning_content":"why","tool_calls":[]},"finish_reason":"max_tokens","other":null,"provider_specific_fields":{"native":"value"}}
    ],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#;
    let expected = r#"{"id":"chatcmpl-m","object":"chat.completion","created":1,"model":"client","choices":[
        {"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"},
        {"index":1,"message":{"role":"assistant","content":"no","refusal":"declined","reasoning_content":"why"},"finish_reason":"length","provider_specific_fields":{"native":"value","native_finish_reason":"max_tokens"}}
    ],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#;
    assert_eq!(
        mantle_response(body, r#""temperature":0.5"#).await,
        serde_json::from_str::<ParamMap>(expected).unwrap()
    );
}

#[tokio::test]
async fn mantle_legacy_function_call() {
    let body = r#"{"model":"upstream","choices":[
        {"index":0,"finish_reason":"stop","message":{"role":"assistant","content":null,"function_call":{"name":null,"arguments":"{}","id":"call_1"}}},
        {"index":1,"finish_reason":"stop","message":{"role":"assistant","function_call":{"name":"lookup","arguments":"{\"id\":1}","index":0,"extra":null,"metadata":{"key":null}}}}
    ]}"#;
    let reply = mantle_response(body, r#""temperature":0.5"#).await;
    let expected = r#"[
        {"index":0,"finish_reason":"stop","message":{"role":"assistant","content":null,"function_call":{"arguments":"{}","id":"call_1"}}},
        {"index":1,"finish_reason":"stop","message":{"role":"assistant","content":null,"function_call":{"name":"lookup","arguments":"{\"id\":1}","index":0,"metadata":{"key":null}}}}
    ]"#;
    assert_eq!(
        reply.get("choices"),
        Some(&serde_json::from_str::<ParamValue>(expected).unwrap())
    );
}

#[tokio::test]
async fn mantle_json_mode_null_tool_id() {
    let body = r#"{"model":"upstream","choices":[{"index":0,"finish_reason":"stop","message":{
        "role":"assistant","content":null,"reasoning_content":"why",
        "tool_calls":[{"id":null,"type":"function","function":{"name":"answer","arguments":"{\"city\":\"Paris\"}"}}]
    }}]}"#;
    let reply = mantle_response(body, r#""json_mode":true"#).await;
    let expected = r#"[{"index":0,"finish_reason":"stop","message":{
        "role":"assistant","content":"{\"city\":\"Paris\"}","reasoning_content":"why"
    }}]"#;
    assert_eq!(
        reply.get("choices"),
        Some(&serde_json::from_str::<ParamValue>(expected).unwrap())
    );
}

#[tokio::test]
async fn mantle_keeps_tool_calls_without_json_mode() {
    let choices = r#"[{"index":0,"finish_reason":"tool_calls","message":{
        "role":"assistant","content":null,
        "tool_calls":[{"id":"call-1","type":"function","function":{"name":"answer","arguments":"{}"}}]
    }}]"#;
    let body = format!(r#"{{"model":"upstream","choices":{choices}}}"#);
    let reply = mantle_response(&body, r#""json_mode":false"#).await;
    assert_eq!(
        reply.get("choices"),
        Some(&serde_json::from_str::<ParamValue>(choices).unwrap())
    );
}

fn signed_request(request: &Request) {
    assert_eq!(request.line, "POST /openai/v1/chat/completions HTTP/1.1");
    let head = request.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer trusted"),
        "the request carries no bearer authorization"
    );
    let sent: ParamMap = serde_json::from_str(&request.body).unwrap();
    assert!(sent.contains_key("messages"));
    // the native chat completions surface carries the effective stream flag even when the call is buffered
    assert_eq!(sent.get("stream"), Some(&ParamValue::Bool(false)));
    assert!(!sent.contains_key("top_k"));
    assert!(sent.contains_key("max_completion_tokens"));
}

// a provider error is mapped through _map_bedrock_exception: the client reads the mapped type with a null param
async fn mapped_provider_error() {
    let error_body = r#"{"error":{"message":"invalid request","type":"invalid_request_error","param":"messages","code":"invalid_value"}}"#;
    let failing = serve(answer("400 Bad Request", &[], error_body), Duration::ZERO).unwrap();
    let mut inputs = deployment();
    inputs.api_base = format!("http://{}", failing.address);
    inputs.api_key = Some(SecretString::from("trusted"));
    let prepared = prepare(&inputs, false);
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let adapter = BedrockChat::Runtime;
    let upstream = adapter
        .execute(&runtime.remote.client, &prepared, &inputs)
        .await
        .unwrap();
    failing.finish().unwrap();
    let Err(OperationError::Provider { response }) = adapter.decode(&prepared, upstream) else {
        panic!("missing provider failure")
    };
    assert_eq!(response.status, 400);
    let mapped: ParamMap = serde_json::from_slice(&response.body).unwrap();
    let Some(ParamValue::Mapping(error)) = mapped.get("error") else {
        panic!("missing error envelope")
    };
    assert_eq!(
        error.get("type"),
        Some(&ParamValue::Text("invalid_request_error".to_owned()))
    );
    assert_eq!(error.get("param"), Some(&ParamValue::Null));
    assert_eq!(error.get("code"), Some(&ParamValue::Text("400".to_owned())));
}

// Claude Platform deployments differing only by workspace_id must not share one generated identity.
#[test]
fn claude_platform_workspace_identity() {
    let inputs = deployment();
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let aws = runtime.settings.deployments.first().unwrap();
    let one = PlatformInputs {
        workspace_id: Some(String::from("first")),
        aws_workspace_id: None,
        anthropic_hyphen_workspace_id: None,
        anthropic_workspace_id: None,
        unsupported_params: None,
    };
    let two = PlatformInputs {
        workspace_id: Some(String::from("second")),
        aws_workspace_id: None,
        anthropic_hyphen_workspace_id: None,
        anthropic_workspace_id: None,
        unsupported_params: None,
    };
    let first = deployment_id("claude", Some(aws), Some(&one));
    let second = deployment_id("claude", Some(aws), Some(&two));
    assert_ne!(first, second);
    assert_eq!(first, deployment_id("claude", Some(aws), Some(&one)));
    let ids = [first.clone(), second];
    assert_eq!(identity(&ids, Some(first.as_str())), Some(0));
}

#[test]
fn same_group_deployments() {
    assert!(metadata_policy(&[]).is_none());
    let inputs = deployment();
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let deployments = &runtime.settings.deployments;
    let [first, second] = deployments.as_slice() else {
        panic!("expected two AWS deployments")
    };
    let one = deployment_id("same", Some(first), None);
    let two = deployment_id("same", Some(second), None);
    assert_eq!(one, deployment_id("same", Some(first), None));
    assert_eq!(one.len(), 64);
    assert!(one.chars().all(|digit| digit.is_ascii_hexdigit()));
    assert_ne!(one, two);
    assert_ne!(one, deployment_id("same", None, None));
    assert!(!one.contains("first-access"));
    assert!(!one.contains("secret-one"));
    let ids = [one.clone(), two, "manual".to_owned()];
    assert_eq!(identity(&ids, Some(one.as_str())), Some(0));
    assert_eq!(identity(&ids, Some("manual")), Some(2));
    let mut reordered = ids.clone();
    reordered.swap(0, 1);
    assert_eq!(identity(&reordered, Some(&one)), Some(1));
    assert_eq!(identity(&ids, Some("missing")), None);
}
