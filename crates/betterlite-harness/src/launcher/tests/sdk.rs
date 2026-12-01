use std::sync::Arc;

use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::endpoint::route::Route;
use crate::launcher::LaunchedSession;
use crate::relay::gateway::GatewaySend;
use crate::relay::sdk::SdkCalls;
use crate::types::{Harness, StopReason, Usage};

use super::support::{
    FakeGateway, Fixture, RecordingSdk, SDK_KEY, StubDeepAgents, launch_args, mentions, object,
    sdk_settings, served,
};

#[rstest]
#[case::claude(Harness::ClaudeCode, Route::Messages, "hello from fake claude")]
#[case::codex(Harness::Codex, Route::Responses, "hello from fake codex")]
#[case::opencode(Harness::OpenCode, Route::Chat, "hello from fake opencode")]
#[tokio::test]
async fn sdk_turn(#[case] harness: Harness, #[case] route: Route, #[case] text: &str) {
    let fixture = Fixture::new();
    let sdk = Arc::new(RecordingSdk::complete(
        object(r#"{"usage": {"input_tokens": 3, "output_tokens": 2}}"#),
        Decimal::new(5, 1),
    ));
    let calls: Arc<dyn SdkCalls> = Arc::<RecordingSdk>::clone(&sdk);
    let gateway = Arc::new(FakeGateway::new());
    let sender: Arc<dyn GatewaySend> = Arc::<FakeGateway>::clone(&gateway);
    let args = launch_args(harness, &fixture, sdk_settings());
    let mut session =
        LaunchedSession::open(args, served(calls, Some(sender)), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.text, text);
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 3,
            output_tokens: 2,
            calls: 1,
        }
    );
    assert_eq!(result.cost, Decimal::new(5, 1));
    let recorded = sdk.calls();
    assert_eq!(recorded.len(), 1);
    let (seen_route, seen_args) = &recorded[0];
    assert_eq!(*seen_route, route);
    assert_eq!(
        seen_args.get("model"),
        Some(&Json::Text(String::from("anthropic/test-model")))
    );
    assert_eq!(
        seen_args.get("api_key"),
        Some(&Json::Text(String::from(SDK_KEY)))
    );
    assert!(seen_args.get("api_base").is_none());
    assert!(gateway.calls().is_empty());
    let record = fixture.record("hello");
    assert_eq!(record.status, "200");
    assert!(!record.token.is_empty());
    assert_ne!(record.token, SDK_KEY);
}

#[rstest]
#[case::claude(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[tokio::test]
async fn sdk_key_not_in_cli(#[case] harness: Harness) {
    let fixture = Fixture::new();
    let sdk = Arc::new(RecordingSdk::complete(
        object(r#"{"usage": {"input_tokens": 3, "output_tokens": 2}}"#),
        Decimal::new(5, 1),
    ));
    let calls: Arc<dyn SdkCalls> = Arc::<RecordingSdk>::clone(&sdk);
    let args = launch_args(harness, &fixture, sdk_settings());
    let mut session = LaunchedSession::open(args, served(calls, None), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let _result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    let records = fixture.records();
    assert_eq!(records.len(), 1);
    assert!(!mentions(&records[0], SDK_KEY));
}
