#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_harness::context::SessionSettings;
use betterlite_harness::deepagents::sandbox_backend::usage::UsageCallback;
use betterlite_harness::deepagents::transformation::config::DeepAgentsHarnessConfig;
use betterlite_harness::deepagents::transformation::message::{
    Content, Message, MessageKind, MessageUsage,
};
use betterlite_harness::deepagents::transformation::{INSTALL_HINT, MODEL_NODE};
use betterlite_harness::endpoint::cost::{CostError, CostPerToken};
use betterlite_harness::endpoint::random::SystemRandom;
use betterlite_harness::errors::HarnessError;
use betterlite_harness::launcher::LaunchedSession;
use betterlite_harness::launcher::args::LaunchArgs;
use betterlite_harness::relay::sdk::{SdkCallError, SdkCalls, SdkReply};
use betterlite_harness::sandbox::local::LocalSandbox;
use betterlite_harness::sandbox::local::process::PROCESS_KILL_GRACE;
use betterlite_harness::session::SessionParameters;
use betterlite_harness::session::routing::ProxySettings;
use betterlite_harness::session_runtime::endpoint::ServedEndpoints;
use betterlite_harness::session_runtime::error::SessionRuntimeError;
use betterlite_harness::types::{Harness, JsonObject, PermissionMode, StopReason};
use betterlite_sdk::call_setup::RequestMap;
use futures_util::stream;
use rust_decimal::Decimal;
use tempfile::TempDir;

use crate::handler::DeepAgentsHandler;
use crate::handler::graph::{
    AgentRuntime, AgentSpec, Graph, GraphInput, GraphState, GraphStream, MissingRuntime, RunConfig,
    StreamPart,
};

const REPLY: &str = "deep agents hello";

struct FakeRuntime;

struct FakeGraph;

impl AgentRuntime for FakeRuntime {
    type Graph = FakeGraph;

    fn load_deps(&self) -> Result<(), HarnessError> {
        Ok(())
    }

    fn build_agent(&self, _spec: AgentSpec) -> Result<FakeGraph, HarnessError> {
        Ok(FakeGraph)
    }

    fn general_subagent(&self) -> JsonObject {
        JsonObject::new()
    }

    fn openai_messages(&self, _messages: &[Message]) -> Vec<JsonObject> {
        Vec::new()
    }

    fn usage_callback(&self, _cost_model: Option<String>) -> Option<UsageCallback> {
        None
    }
}

fn ai_message() -> Message {
    Message {
        kind: MessageKind::Ai,
        content: Content::Text(String::from(REPLY)),
        reasoning_content: String::new(),
        tool_calls: Vec::new(),
        tool_call_id: String::new(),
        name: None,
        is_error: false,
        usage: MessageUsage::default(),
        reported_cost: None,
    }
}

impl Graph for FakeGraph {
    fn stream(&self, _input: GraphInput, _config: RunConfig) -> GraphStream {
        Box::pin(stream::iter([Ok(StreamPart::Message {
            message: Box::new(ai_message()),
            node: String::from(MODEL_NODE),
        })]))
    }

    fn state(&self, _config: RunConfig) -> GraphState {
        GraphState {
            messages: vec![ai_message()],
            structured_response: None,
        }
    }
}

struct NoCalls;

fn unused_call() -> SdkCallError {
    SdkCallError {
        error_type: String::from("HarnessError"),
        message: String::from("Deep Agents must not call the SDK"),
        status: None,
    }
}

#[async_trait]
impl SdkCalls for NoCalls {
    async fn messages(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        Err(unused_call())
    }

    async fn chat(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        Err(unused_call())
    }

    async fn responses(&self, _args: RequestMap) -> Result<SdkReply, SdkCallError> {
        Err(unused_call())
    }
}

struct ZeroPrices;

impl CostPerToken for ZeroPrices {
    fn cost_per_token(
        &self,
        _model: &str,
        _input_tokens: u64,
        _output_tokens: u64,
    ) -> Result<Decimal, CostError> {
        Ok(Decimal::ZERO)
    }
}

fn endpoints() -> ServedEndpoints {
    ServedEndpoints {
        calls: Arc::new(NoCalls),
        gateway: None,
        prices: Arc::new(ZeroPrices),
        random: Arc::new(SystemRandom),
    }
}

fn settings() -> SessionSettings {
    SessionSettings {
        model: Some(String::from("openai/gpt-4o")),
        gateway: None,
        api_key: None,
        api_base: None,
        instructions: None,
        skills: Vec::new(),
        disable_tools: Vec::new(),
        permissions: PermissionMode::Full,
        on_approval: None,
        output_schema: None,
        max_turns: None,
        timeout: None,
        metadata: JsonObject::new(),
        options: None,
    }
}

struct Fixture {
    _root: TempDir,
    work: PathBuf,
    sandbox: Arc<LocalSandbox>,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let temp = root.path().join("temp");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&temp).unwrap();
        let sandbox =
            Arc::new(LocalSandbox::new(&work, &BTreeMap::new(), temp, PROCESS_KILL_GRACE).unwrap());
        Self {
            _root: root,
            work,
            sandbox,
        }
    }

    fn args(&self) -> LaunchArgs<Arc<LocalSandbox>> {
        LaunchArgs {
            harness: Harness::DeepAgents,
            sandbox: Arc::clone(&self.sandbox),
            parameters: SessionParameters {
                settings: settings(),
                install: false,
            },
            proxy: ProxySettings::default(),
            directory: self.work.clone(),
        }
    }
}

#[tokio::test]
async fn fake_graph_turn() {
    let fixture = Fixture::new();
    let handler = DeepAgentsHandler {
        config: DeepAgentsHarnessConfig,
        runtime: FakeRuntime,
        graph: None,
        thread_id: None,
        skip_tools: BTreeSet::new(),
    };
    let args = fixture.args();
    let mut session = LaunchedSession::open(args, endpoints(), handler).unwrap();
    session.start().await.unwrap();
    let result = session.arun(String::from("hello")).await.unwrap();
    session.close().await;
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.text, REPLY);
}

#[tokio::test]
async fn missing_runtime_hint() {
    let fixture = Fixture::new();
    let handler = DeepAgentsHandler {
        config: DeepAgentsHarnessConfig,
        runtime: MissingRuntime,
        graph: None,
        thread_id: None,
        skip_tools: BTreeSet::new(),
    };
    let args = LaunchArgs {
        harness: Harness::DeepAgents,
        sandbox: Arc::clone(&fixture.sandbox),
        parameters: SessionParameters {
            settings: settings(),
            install: false,
        },
        proxy: ProxySettings::default(),
        directory: fixture.work.clone(),
    };
    let mut session = LaunchedSession::open(args, endpoints(), handler).unwrap();
    let error = session.start().await.unwrap_err();
    session.close().await;
    match error {
        SessionRuntimeError::Harness(HarnessError::InstallFailed(source)) => {
            assert!(source.to_string().contains(INSTALL_HINT));
        }
        other @ SessionRuntimeError::Harness(_)
        | other @ SessionRuntimeError::Validation(_)
        | other @ SessionRuntimeError::TurnRunning
        | other @ SessionRuntimeError::Endpoint { .. } => {
            panic!("expected the install hint, got {other:?}");
        }
    }
}
