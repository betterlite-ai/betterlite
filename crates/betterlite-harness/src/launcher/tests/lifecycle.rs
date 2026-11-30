use std::sync::Arc;

use futures_util::StreamExt as _;

use crate::agent_api::args::StateInput;
use crate::agent_api::error::AgentBuildError;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::launcher::LaunchedSession;
use crate::launcher::args::{LaunchArgs, ResumeLaunch};
use crate::relay::gateway::GatewaySend;
use crate::relay::sdk::SdkCalls;
use crate::sandbox::docker::DockerSandbox;
use crate::sandbox::local::LocalSandbox;
use crate::session::SessionParameters;
use crate::session::routing::ProxySettings;
use crate::session::validation::ValidationError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::runtime::SyncRuntime;
use crate::types::{Capability, Harness, StopReason, Usage};

use super::support::{
    FakeGateway, Fixture, RecordingSdk, StartFails, StubDeepAgents, capability_settings, connects,
    deep_agents_settings, launch_args, object, port, resumes, sdk_endpoints, sdk_settings, served,
    settings, structured_settings,
};

#[tokio::test]
async fn two_turns_resume() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let first = session.arun(String::from("first")).await.unwrap();
    let second = session.arun(String::from("second")).await.unwrap();
    session.close().await;
    assert_eq!(first.text, "hello from fake claude");
    assert_eq!(second.text, "hello from fake claude");
    assert_eq!(session.results().len(), 2);
    assert!(!resumes(&fixture.record("first"), "fake-claude-session"));
    assert!(resumes(&fixture.record("second"), "fake-claude-session"));
    assert!(matches!(
        session.start().await,
        Err(SessionRuntimeError::Harness(HarnessError::SessionClosed))
    ));
}

#[tokio::test]
async fn detach_resume_from_bytes() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let first = session.arun(String::from("first")).await.unwrap();
    assert_eq!(first.text, "hello from fake claude");
    let state = session.detach().await;
    assert_eq!(state.harness, Harness::ClaudeCode);
    assert_eq!(
        state.native_session_id.as_deref(),
        Some("fake-claude-session")
    );
    assert_eq!(state.model.as_deref(), Some("anthropic/test-model"));
    let bytes = state.dumps().unwrap();
    let resume = ResumeLaunch {
        state: StateInput::Bytes(bytes),
        sandbox: fixture.sandbox(),
        parameters: SessionParameters {
            settings: settings(None),
            install: false,
        },
        proxy: ProxySettings::default(),
        directory: fixture.work.clone(),
    };
    let mut resumed = LaunchedSession::resume(resume, sdk_endpoints(), StubDeepAgents).unwrap();
    assert!(matches!(resumed, LaunchedSession::ClaudeCode(_)));
    resumed.start().await.unwrap();
    let second = resumed.arun(String::from("second")).await.unwrap();
    resumed.close().await;
    assert_eq!(second.text, "hello from fake claude");
    assert!(resumes(&fixture.record("second"), "fake-claude-session"));
}

#[tokio::test]
async fn resume_bad_state_fails() {
    let fixture = Fixture::new();
    let resume = ResumeLaunch {
        state: StateInput::Bytes(Vec::from(b"not a harness state")),
        sandbox: fixture.sandbox(),
        parameters: SessionParameters {
            settings: settings(None),
            install: false,
        },
        proxy: ProxySettings::default(),
        directory: fixture.work.clone(),
    };
    let Err(error) = LaunchedSession::<Arc<LocalSandbox>, StubDeepAgents>::resume(
        resume,
        sdk_endpoints(),
        StubDeepAgents,
    ) else {
        panic!("resuming from an unreadable state must fail");
    };
    assert!(matches!(error, AgentBuildError::State(_)));
    assert!(fixture.records().is_empty());
}

#[tokio::test]
async fn capability_before_start() {
    let fixture = Fixture::new();
    let sdk = Arc::new(RecordingSdk::failing());
    let calls: Arc<dyn SdkCalls> = Arc::<RecordingSdk>::clone(&sdk);
    let args = launch_args(Harness::Codex, &fixture, capability_settings());
    let Err(error) = LaunchedSession::open(args, served(calls, None), StubDeepAgents) else {
        panic!("Codex must refuse disable_tools before the session starts");
    };
    match error {
        AgentBuildError::Session(SessionRuntimeError::Validation(ValidationError::Harness(
            HarnessError::CapabilityUnsupported {
                harness,
                capability,
            },
        ))) => {
            assert_eq!(harness, Harness::Codex);
            assert_eq!(capability, Capability::ToolFiltering);
        }
        other @ AgentBuildError::Build(_)
        | other @ AgentBuildError::Session(_)
        | other @ AgentBuildError::State(_)
        | other @ AgentBuildError::NoNativeId => {
            panic!("expected a capability error, got {other:?}");
        }
    }
    assert!(sdk.calls().is_empty());
    assert!(fixture.records().is_empty());
}

#[tokio::test]
async fn start_forwards_to_handler() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::DeepAgents, &fixture, deep_agents_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StartFails).unwrap();
    let error = session.start().await.unwrap_err();
    match error {
        SessionRuntimeError::Harness(HarnessError::InstallFailed(_)) => {}
        other @ SessionRuntimeError::Harness(_)
        | other @ SessionRuntimeError::Validation(_)
        | other @ SessionRuntimeError::TurnRunning
        | other @ SessionRuntimeError::Endpoint { .. } => {
            panic!("expected the handler start error, got {other:?}");
        }
    }
    session.close().await;
}

#[tokio::test]
async fn history_needs_capability() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    let error = session.history().await.unwrap_err();
    match error {
        SessionRuntimeError::Harness(HarnessError::CapabilityUnsupported {
            harness,
            capability,
        }) => {
            assert_eq!(harness, Harness::ClaudeCode);
            assert_eq!(capability, Capability::History);
        }
        other @ SessionRuntimeError::Harness(_)
        | other @ SessionRuntimeError::Validation(_)
        | other @ SessionRuntimeError::TurnRunning
        | other @ SessionRuntimeError::Endpoint { .. } => {
            panic!("expected the history capability error, got {other:?}");
        }
    }
    session.close().await;
}

#[tokio::test]
async fn stream_ends_with_done() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let events = {
        let mut stream = session.astream(String::from("hello"));
        let mut collected = Vec::new();
        while let Some(item) = stream.next().await {
            collected.push(item.unwrap());
        }
        collected
    };
    let state = session.stop().await;
    assert_eq!(state.harness, Harness::ClaudeCode);
    assert_eq!(
        state.native_session_id.as_deref(),
        Some("fake-claude-session")
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Done { .. }))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Text { .. }))
    );
    let Some(Event::Done { result }) = events.last() else {
        panic!("the stream must end with a Done event");
    };
    assert_eq!(result.stop_reason, StopReason::Done);
}

#[tokio::test]
async fn structured_output_parsed() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, structured_settings());
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(
        result.output,
        Some(object(r#"{"city": "Paris", "country": "France"}"#))
    );
    assert_eq!(session.cost(), result.cost);
    assert_eq!(session.usage().unwrap(), result.usage);
}

#[tokio::test]
async fn run_once_closes() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let result =
        LaunchedSession::run_once(args, String::from("hello"), sdk_endpoints(), StubDeepAgents)
            .await
            .unwrap();
    assert_eq!(result.text, "hello from fake claude");
    let record = fixture.record("hello");
    assert!(!connects(port(&record)).await);
}

#[tokio::test]
async fn stream_once_closes() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let mut stream =
        LaunchedSession::stream_once(args, String::from("hello"), sdk_endpoints(), StubDeepAgents)
            .unwrap();
    let mut last = None;
    while let Some(item) = stream.next().await {
        last = Some(item.unwrap());
    }
    let Some(Event::Done { result }) = last else {
        panic!("the stream must end with a Done event");
    };
    assert_eq!(result.text, "hello from fake claude");
    let record = fixture.record("hello");
    assert!(!connects(port(&record)).await);
}

#[test]
fn sync_run_once() {
    let fixture = Fixture::new();
    let args = launch_args(Harness::ClaudeCode, &fixture, sdk_settings());
    let runtime = SyncRuntime::new().unwrap();
    let result = runtime
        .run("b143-sync-run-once", async move {
            LaunchedSession::run_once(args, String::from("hello"), sdk_endpoints(), StubDeepAgents)
                .await
        })
        .unwrap()
        .unwrap();
    assert_eq!(result.text, "hello from fake claude");
    assert_eq!(fixture.records().len(), 1);
}

#[tokio::test]
async fn docker_session_builds() {
    let fixture = Fixture::new();
    let sandbox = Arc::new(
        DockerSandbox::new(
            String::from("betterlite/harness-test"),
            Vec::new(),
            Some(String::from("/work")),
            Vec::new(),
            None,
        )
        .unwrap(),
    );
    let args = LaunchArgs {
        harness: Harness::ClaudeCode,
        sandbox,
        parameters: SessionParameters {
            settings: sdk_settings(),
            install: false,
        },
        proxy: ProxySettings::default(),
        directory: fixture.work.clone(),
    };
    let mut session = LaunchedSession::open(args, sdk_endpoints(), StubDeepAgents).unwrap();
    assert!(matches!(&session, LaunchedSession::ClaudeCode(_)));
    assert_eq!(session.harness(), Harness::ClaudeCode);
    assert_eq!(session.session_id().len(), 32);
    assert_eq!(session.state().workdir, "/work");
    session.close().await;
}

#[tokio::test]
async fn deep_agents_injected() {
    let fixture = Fixture::new();
    let sdk = Arc::new(RecordingSdk::failing());
    let calls: Arc<dyn SdkCalls> = Arc::<RecordingSdk>::clone(&sdk);
    let gateway = Arc::new(FakeGateway::new());
    let sender: Arc<dyn GatewaySend> = Arc::<FakeGateway>::clone(&gateway);
    let args = launch_args(Harness::DeepAgents, &fixture, deep_agents_settings());
    let mut session =
        LaunchedSession::open(args, served(calls, Some(sender)), StubDeepAgents).unwrap();
    session.start().await.unwrap();
    let result = session.arun(String::from("deep hello")).await.unwrap();
    session.close().await;
    assert_eq!(session.harness(), Harness::DeepAgents);
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.text, "deep hello");
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 5,
            output_tokens: 6,
            calls: 1,
        }
    );
    assert!(sdk.calls().is_empty());
    assert!(gateway.calls().is_empty());
}
