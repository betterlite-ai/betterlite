use std::str::from_utf8;
use std::sync::Arc;

use rstest::rstest;
use rust_decimal::Decimal;

use crate::launcher::LaunchedSession;
use crate::relay::sdk::SdkCalls;
use crate::types::{FileChangeKind, Harness, StopReason, Usage};

use super::support::{
    Fixture, GATEWAY_KEY, GatewayServer, RecordingSdk, StubDeepAgents, gateway_settings, header,
    launch_args, mentions, object, served,
};

#[rstest]
#[case::claude(
    Harness::ClaudeCode,
    "/v1/messages",
    "harness,claude_code",
    "hello from fake claude"
)]
#[case::codex(
    Harness::Codex,
    "/v1/responses",
    "harness,codex",
    "hello from fake codex"
)]
#[case::opencode(
    Harness::OpenCode,
    "/v1/chat/completions",
    "harness,opencode",
    "hello from fake opencode"
)]
#[tokio::test]
async fn gateway_turn(
    #[case] harness: Harness,
    #[case] route: &str,
    #[case] tags: &str,
    #[case] text: &str,
) {
    let fixture = Fixture::new();
    let gateway = GatewayServer::start().await;
    let calls: Arc<dyn SdkCalls> = Arc::new(RecordingSdk::failing());
    let args = launch_args(harness, &fixture, gateway_settings(&gateway.base_url));
    let mut session = LaunchedSession::open(args, served(calls, None), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.text, text);
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 11,
            output_tokens: 7,
            calls: 1,
        }
    );
    assert_eq!(result.cost, Decimal::new(25, 2));
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].path, "hello.txt");
    assert_eq!(result.files[0].kind, FileChangeKind::Created);
    let recorded = gateway.gateway.calls();
    assert_eq!(recorded.len(), 1);
    let call = &recorded[0];
    assert_eq!(call.path, route);
    let bearer = format!("Bearer {GATEWAY_KEY}");
    assert_eq!(header(call, "authorization"), Some(bearer.as_str()));
    assert_eq!(header(call, "x-litellm-tags"), Some(tags));
    let metadata = header(call, "x-litellm-spend-logs-metadata").unwrap();
    assert_eq!(object(metadata), object(r#"{"team": "qa"}"#));
    let body = object(from_utf8(&call.body).unwrap());
    assert_eq!(
        body.get("model").and_then(|value| value.as_str()),
        Some("team-group")
    );
    let record = fixture.record("hello");
    assert_eq!(record.status, "200");
    assert!(!record.token.is_empty());
    assert_ne!(record.token, GATEWAY_KEY);
}

#[rstest]
#[case::claude(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[tokio::test]
async fn gateway_key_not_in_cli(#[case] harness: Harness) {
    let fixture = Fixture::new();
    let gateway = GatewayServer::start().await;
    let calls: Arc<dyn SdkCalls> = Arc::new(RecordingSdk::failing());
    let args = launch_args(harness, &fixture, gateway_settings(&gateway.base_url));
    let mut session = LaunchedSession::open(args, served(calls, None), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let _result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    let records = fixture.records();
    assert_eq!(records.len(), 1);
    assert!(!mentions(&records[0], GATEWAY_KEY));
}
