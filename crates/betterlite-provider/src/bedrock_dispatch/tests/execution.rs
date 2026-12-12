#![cfg(test)]
use super::super::{
    BedrockChat, BedrockChatPrepared, Globals, reply,
    runtime::{BedrockRuntime, identity, user_urls},
    transform::Inputs,
    wire,
};
use super::catalog;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::{ChatCompletion, ChatOperation, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply as answer;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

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
    request.passthrough.insert("extra_headers".to_owned(),serde_json::json!({"x-test":"kept"}));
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
        drop: false,
    };
    let signed = wire::request(shared, &request).await.unwrap();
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

#[test]
fn buffered_converse() {
    let mut inputs = deployment();
    inputs.model = "converse/test".to_owned();
    let prepared = prepare(&inputs, false);
    let data = br#"{"output":{"message":{"role":"assistant","content":[{"text":"answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let reply = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: data.to_vec(),
    };
    let result = BedrockChat::Runtime
        .decode(&prepared, Upstream::Buffered(reply))
        .unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(chat)) = result else {
        panic!("missing chat")
    };
    assert_eq!(chat.usage.total_tokens, 5);
    assert_eq!(
        chat.choices.first().unwrap().message.content.as_deref(),
        Some("answer")
    );
    assert_eq!(chat.model, "client");
}

#[tokio::test]
async fn split_reasoning() {
    let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"<reas\"}}]}\n\nda";
    let rest = b"ta: {\"choices\":[{\"delta\":{\"content\":\"oning>why</reasoning>answer\"}}]}\n\ndata: [DONE]";
    let chunks = stream::iter([Ok(first.to_vec()), Ok(rest.to_vec())]).boxed();
    let output = reply::frames(chunks).try_collect::<Vec<_>>().await.unwrap();
    let text = String::from_utf8(output.concat()).unwrap();
    assert!(text.contains(r#""reasoning_content":"why""#));
    assert!(text.contains(r#""content":"answer""#));
    assert!(text.ends_with("data: [DONE]\n\n"));
}

#[tokio::main(flavor = "current_thread")]
pub(super) async fn http_dispatch() {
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
    assert_eq!(request.line, "POST /openai/v1/chat/completions HTTP/1.1");
    assert!(
        request
            .head
            .to_lowercase()
            .contains("authorization: bearer trusted")
    );
    let sent: ParamMap = serde_json::from_str(&request.body).unwrap();
    assert!(sent.contains_key("messages"));
    assert!(!sent.contains_key("stream"));
    assert!(!sent.contains_key("top_k"));
    assert!(sent.contains_key("max_completion_tokens"));
    let result = adapter.decode(&prepared, upstream).unwrap();
    let OperationResult::Chat(ChatCompletion::OpenAi(chat)) = result else {
        panic!("missing runtime response")
    };
    assert_eq!(chat.id, "chatcmpl-answer");
    assert_eq!(chat.model, "client");
}
