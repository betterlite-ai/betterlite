use betterlite_config::vertex::VertexDispatchSettings;
use std::collections::{BTreeMap, BTreeSet};
use std::str::from_utf8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_config::sections::mock_response::selection::MockPermission;
use betterlite_config::sections::mock_response::{MockResponse, UsageDefaults};
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep};
use url::Url;
use uuid::Uuid;

use crate::api::messages_context_clear::constants::COMPACT_SUMMARY_SYSTEM_PREFIX;
use crate::api::messages_context_clear::result::CompactionKind;
use crate::api::summary_execution::completion::{
    ExecutorCompletion, SummaryCall, SummaryCompletion as _,
};
use crate::mock::{chat, embedding};

use super::support::{Fixture, Port, Sample, capture_logs, list, object, run};

const MODEL: &str = "main-model";
const MOCK_ID: &str = "sum-mock";

fn fixed_clock() -> u64 {
    1_700_000_000
}

fn fixed_id() -> Uuid {
    Uuid::from_u128(7)
}

fn outbound() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the proxy policy resolves"),
    );
    ProxiedClient::outbound(&policy).expect("the outbound client builds")
}

fn executor(responses: BTreeMap<String, MockResponse>, usage: UsageDefaults) -> ChatExecutor {
    ChatExecutor {
        vertex_dispatch_settings: VertexDispatchSettings::default(),
        vertex_chat: None,
        client: outbound(),
        deployments: Vec::new(),
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        random: Mutex::new(StdRng::seed_from_u64(7)),
        clock: fixed_clock,
        next_id: fixed_id,
        mock: MockSettings {
            responses,
            mock_timeouts: BTreeSet::new(),
            usage,
            permission: MockPermission::default(),
        },
        mock_chat: chat::response,
        mock_embedding: embedding::response,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds"),
        bundled_catalog: Arc::default(),
    }
}

fn deployment(model_id: &str, api_base: &str) -> ChatDeployment {
    ChatDeployment {
        vertex_project: None,
        vertex_location: None,
        vertex_credentials: None,
        vertex_project_alias: None,
        vertex_location_alias: None,
        vertex_credentials_alias: None,
        vertex_project_secondary: None,
        vertex_location_secondary: None,
        vertex_credentials_secondary: None,
        base_model: None,
        model_group: String::from("sum"),
        litellm_model: String::from("openai/gpt-4o-mini"),
        provider: Provider::OpenAi {
            model: String::from("gpt-4o-mini"),
        },
        api_base: api_base.to_owned(),
        endpoint: Url::parse(&format!("{api_base}/chat/completions"))
            .expect("the endpoint is a URL"),
        authorization: None,
        api_key: Some(SecretString::from("sk-test")),
        organization: None,
        timeout: Duration::from_mins(100),
        timeout_seconds: 6000.0,
        model_id: model_id.to_owned(),
        weight: 0,
        rpm: 0,
        tpm: 0,
        global_drop_params: false,
        drop_policy: DeploymentDropPolicy::default(),
        request_params: DeploymentRequestParams::default(),
        use_xai_oauth: false,
    }
}

fn mock_answers(answer: &str) -> BTreeMap<String, MockResponse> {
    BTreeMap::from([(String::from(MOCK_ID), MockResponse::Text(answer.to_owned()))])
}

#[tokio::test]
async fn a_mock_provider_executor_runs_the_summary_end_to_end() {
    let usage = UsageDefaults {
        prompt_tokens: 12,
        completion_tokens: 3,
    };
    let executor = executor(mock_answers("<summary> NEW </summary>"), usage);
    let deployment = deployment(MOCK_ID, "http://127.0.0.1:9/v1");
    let completion = ExecutorCompletion {
        executor: &executor,
        deployment: &deployment,
    };
    let fixture = Fixture::new();
    let result = run(
        &fixture,
        Sample::new().request(MODEL),
        Port::Direct(&completion),
    )
    .await
    .expect("the editor runs");
    let block = result.compaction_block.clone().expect("a compaction block");
    assert_eq!(block.kind, CompactionKind::Compaction);
    assert_eq!(block.content.as_deref(), Some("NEW"));
    let edit = result.applied_edits.first().expect("one applied edit");
    assert_eq!(edit.summary_input_tokens, Some(12));
    assert_eq!(edit.summary_output_tokens, Some(3));
    let system = format!("{COMPACT_SUMMARY_SYSTEM_PREFIX}NEW\n\nBASE SYSTEM");
    assert_eq!(result.system, Some(DecisionJson::Text(system)));
}

#[tokio::test]
async fn a_mock_provider_failure_is_a_summary_call_failure() {
    let executor = executor(
        mock_answers("litellm.RateLimitError"),
        UsageDefaults::default(),
    );
    let deployment = deployment(MOCK_ID, "http://127.0.0.1:9/v1");
    let completion = ExecutorCompletion {
        executor: &executor,
        deployment: &deployment,
    };
    let fixture = Fixture::new();
    let (logs, _guard) = capture_logs();
    let result = run(
        &fixture,
        Sample::new().request(MODEL),
        Port::Direct(&completion),
    )
    .await
    .expect("the editor runs");
    let edit = result.applied_edits.first().expect("one applied edit");
    assert_eq!(edit.error.as_deref(), Some("summary_call_failed"));
    assert!(result.compaction_block.is_none());
    assert!(logs.contains("summary call failed: the provider answered with status 429"));
}

#[tokio::test]
async fn a_max_tokens_past_u32_fails_the_summary_call() {
    let executor = executor(
        mock_answers("<summary> NEW </summary>"),
        UsageDefaults::default(),
    );
    let deployment = deployment(MOCK_ID, "http://127.0.0.1:9/v1");
    let completion = ExecutorCompletion {
        executor: &executor,
        deployment: &deployment,
    };
    let mut fixture = Fixture::new();
    let settings = fixture.settings.as_mut().expect("one summary settings");
    settings.context_management_summary_max_tokens = u64::from(u32::MAX).saturating_add(1);
    let (logs, _guard) = capture_logs();
    let result = run(
        &fixture,
        Sample::new().request(MODEL),
        Port::Direct(&completion),
    )
    .await
    .expect("the editor runs");
    let edit = result.applied_edits.first().expect("one applied edit");
    assert_eq!(edit.error.as_deref(), Some("summary_call_failed"));
    assert!(
        logs.contains(
            "summary call failed: the request body is not a valid chat completion request"
        )
    );
}

const WIRE_MESSAGES: &str = r#"[
    {"role":"system","content":"SYS"},
    {"role":"assistant","content":"ack","thinking_blocks":null,"reasoning_content":"why"},
    {"role":"user","content":"question"}
]"#;

// litellm.completion drops every None message field before the provider call, so thinking_blocks never reaches the wire
#[tokio::test]
async fn the_summary_wire_drops_null_message_fields() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let address = listener.local_addr().expect("the address");
    let executor = executor(BTreeMap::new(), UsageDefaults::default());
    let deployment = deployment("wire", &format!("http://{address}/v1"));
    let completion = ExecutorCompletion {
        executor: &executor,
        deployment: &deployment,
    };
    let messages = list(WIRE_MESSAGES);
    let metadata = object("{}");
    let call = SummaryCall {
        model: "sum",
        messages: &messages,
        max_tokens: 4096,
        timeout_seconds: 60.0,
        metadata: &metadata,
        user: None,
        allowed_model_region: None,
    };
    let (outcome, request) = tokio::join!(completion.complete(call), answer_with(listener));
    let answer = outcome.expect("the summary call runs");
    assert!(answer.usage.is_some(), "the provider answered with usage");
    assert_the_wire_assistant(&request);
}

fn assert_the_wire_assistant(request: &str) {
    let body = object(request.split_once("\r\n\r\n").expect("a head and a body").1);
    let Some(Json::List(sent)) = body.get("messages") else {
        panic!("the provider body carries the messages");
    };
    let Some(Json::Object(assistant)) = sent.get(1) else {
        panic!("the second message is the assistant turn");
    };
    assert!(
        !assistant.contains_key("thinking_blocks"),
        "the null field is dropped: {assistant:?}"
    );
    assert_eq!(
        assistant.get("reasoning_content").and_then(Json::as_str),
        Some("why"),
        "a non-null field stays"
    );
}

// reads one whole request so the client finishes writing, then answers with a summary
async fn answer_with(listener: TcpListener) -> String {
    let (mut stream, _) = listener.accept().await.expect("the connection");
    let request = read_http_request(&mut stream).await;
    let answer = br#"{"id":"chatcmpl-1","object":"chat.completion","created":0,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"<summary> NEW </summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        answer.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("the response head");
    stream.write_all(answer).await.expect("the response body");
    request
}

async fn read_http_request(stream: &mut TcpStream) -> String {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(head_end) = received
            .windows(4)
            .position(|window| window == b"\r\n\r\n".as_slice())
        {
            let head = from_utf8(&received[..head_end]).expect("the request head is UTF-8");
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("a content length"))
                })
                .expect("a content length");
            if received.len() >= head_end.saturating_add(4).saturating_add(length) {
                break;
            }
        }
        let read = stream.read(&mut chunk).await.expect("the request bytes");
        assert_ne!(read, 0, "the client sends its whole request");
        received.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(received).expect("the request is UTF-8")
}

async fn hold_open(listener: TcpListener) {
    let (mut stream, _) = listener.accept().await.expect("the connection");
    let mut chunk = [0_u8; 4096];
    let read = stream.read(&mut chunk).await.expect("the request bytes");
    assert_ne!(read, 0, "the client sends its request before the deadline");
    // outlast the 60-second summary deadline, so its timer fires before the socket closes
    sleep(Duration::from_secs(120)).await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_provider_reaches_the_sixty_second_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let address = listener.local_addr().expect("the address");
    let executor = executor(BTreeMap::new(), UsageDefaults::default());
    let deployment = deployment("no-mock", &format!("http://{address}/v1"));
    let completion = ExecutorCompletion {
        executor: &executor,
        deployment: &deployment,
    };
    let fixture = Fixture::new();
    let (logs, _guard) = capture_logs();
    let started = Instant::now();
    let (outcome, ()) = tokio::join!(
        async {
            let outcome = run(
                &fixture,
                Sample::new().request(MODEL),
                Port::Direct(&completion),
            )
            .await;
            (outcome, started.elapsed())
        },
        hold_open(listener),
    );
    let (execution, elapsed) = outcome;
    let result = execution.expect("the editor runs");
    let edit = result.applied_edits.first().expect("one applied edit");
    assert_eq!(edit.error.as_deref(), Some("summary_call_failed"));
    assert!(logs.contains(
        "summary call failed: the provider did not answer within the deployment timeout"
    ));
    assert_eq!(elapsed, Duration::from_secs(60));
}
