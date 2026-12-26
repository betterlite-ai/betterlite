#![cfg(test)]
mod relay;

use super::super::{
    BedrockServicesResult as Output, DispatchError, Operation,
    fixtures::{Action, Fixture, Probe},
};
use super::{fixture, invoke, only, realtime};
use crate::{
    bedrock_agent_dispatch::{BedrockAgentResult, Surface, Transport},
    bedrock_dispatch::{BedrockChatResult, tests::execution::deployment},
    bedrock_interactive_dispatch::{
        BedrockInteractiveResult as Interactive, search, vector_retrieve,
    },
    operation::ChatOperation,
};
use async_trait::async_trait;
use betterlite_bedrock::{
    agentcore_stream::{
        StreamLogger, StreamPostCall,
        transport::{HandlerKind, PostRequest, StreamHandler, StreamHead},
    },
    responses::request::FetchMode,
    signing::target::RegionInputs,
    vector_stores::request::{SearchOptionalParams, SearchQuery},
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::{openai_base_config::Headers, search::provider::SearchQuery as Query};
use futures_util::{StreamExt as _, stream};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use indexmap::IndexMap;
use secrecy::SecretString;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

pub(super) async fn installed() {
    super::boundary::parameters();
    images(FetchMode::Batch).await;
    images(FetchMode::Each).await;
    agent(
        "agentcore/arn:aws:bedrock-agentcore:us-east-1:123456789012:runtime/test",
        Surface::Chat,
    )
    .await;
    agent("claude_platform/claude-sonnet-4-5", Surface::Messages).await;
    search_call().await;
    vector().await;
    relay::send().await;
    realtime::open().await;
}

async fn images(mode: FetchMode) {
    let remote = "https://images.example/file.png";
    let inline = "data:image/png;base64,QQ==";
    let run = fixture(200, "{}");
    let action = Action::Images {
        url: remote.to_owned(),
        data: Some(inline.to_owned()),
        batch: matches!(mode, FetchMode::Batch),
        api_base: None,
        api_key: None,
        leaf_api_base: None,
        leaf_api_key: None,
    };
    let Output::Interactive(out) = run.execute(&action).await.unwrap() else {
        panic!("expected interactive result")
    };
    let Interactive::Responses(reply) = *out else {
        panic!("expected responses")
    };
    let body = String::from_utf8(reply.request.body).unwrap();
    assert!(body.contains(inline));
    assert!(!body.contains(remote));
    assert!(!body.contains("background"));
    assert!(body.contains(r#""model": "openai.gpt-oss-120b""#));
    assert!(!body.contains("bedrock/openai.gpt-oss-120b"));
    assert_eq!(run.sent().len(), 1);
    refused_image(mode, remote).await;
}

async fn refused_image(mode: FetchMode, remote: &str) {
    let refuse = Fixture::default();
    let denied = Action::Images {
        url: remote.to_owned(),
        data: None,
        batch: matches!(mode, FetchMode::Batch),
        api_base: None,
        api_key: None,
        leaf_api_base: None,
        leaf_api_key: None,
    };
    assert!(matches!(
        refuse.execute(&denied).await,
        Err(DispatchError::Interactive(_))
    ));
    assert!(refuse.sent().is_empty());
}

struct Handler;
#[async_trait]
impl StreamHandler for Handler {
    fn kind(&self) -> HandlerKind {
        HandlerKind::Async
    }
    async fn post(&self, request: PostRequest) -> Result<StreamHead, TransportError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let body = if request.url.path() == "/v1/messages" {
            assert_eq!(
                request.headers.get("anthropic-workspace-id").unwrap(),
                "workspace"
            );
            b"native".to_vec()
        } else {
            assert!(request.url.path().ends_with("/invocations"));
            br#"{"response":"answer"}"#.to_vec()
        };
        Ok(StreamHead {
            status: 200,
            headers,
            chunks: stream::iter([Ok(body)]).boxed(),
        })
    }
}
impl StreamLogger for Handler {
    fn post_call(&self, _call: StreamPostCall<'_>) {}
}

async fn agent(model: &str, surface: Surface) {
    let mut settings = deployment();
    model.clone_into(&mut settings.model);
    settings.api_base.clear();
    settings.api_key = Some(SecretString::from("fixture"));
    let fields = match surface {
        Surface::Chat | Surface::Stream => {
            r#"{"messages":[{"role":"user","content":"hello"}],"runtimeSessionId":"session-12345678901234567890123456789","qualifier":"live"}"#
        }
        Surface::Messages => r#"{"messages":[{"role":"user","content":"hello"}],"max_tokens":5}"#,
    };
    let chat = ChatOperation {
        model: model.to_owned(),
        request: serde_json::from_str(fields).unwrap(),
        control: ControlOptions::default(),
    };
    let operation = Operation::Agent(
        Box::new(chat),
        surface,
        &settings,
        Transport {
            handler: Arc::new(Handler),
            logger: &Handler,
        },
    );
    let Output::Agent(result) = invoke(operation).await.unwrap() else {
        panic!("expected agent result")
    };
    match surface {
        Surface::Chat | Surface::Stream => assert!(matches!(
            *result,
            BedrockAgentResult::Chat(BedrockChatResult::Complete(_), _)
        )),
        Surface::Messages => {
            assert!(matches!(*result,BedrockAgentResult::Messages(raw,_) if raw.body==b"native"));
        }
    }
}

async fn search_call() {
    let transport = fixture(
        200,
        r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"[{\"title\":\"Result\",\"url\":\"https://docs.example\",\"text\":\"answer\"}]"}]}}"#,
    );
    let environment = BTreeMap::<String, String>::new();
    let operation = search::Operation {
        query: &Query::Single("service".to_owned()),
        optional_params: &IndexMap::new(),
        configured_tool_name: None,
        headers: Headers::new(),
        configured_protocol_version: None,
        api_base: Some("https://search.example/mcp"),
        configured_gateway_url: None,
        session_region: None,
        api_key: Some(&SecretString::from("fixture")),
        credentials: Probe::identity(),
        lookup: &environment,
        now: UNIX_EPOCH,
        deadline: Duration::from_secs(3),
    };
    let result = invoke(Operation::Search(Box::pin(operation.run(&transport))))
        .await
        .unwrap();
    assert!(matches!(result,Output::Interactive(value) if matches!(*value,Interactive::Search(_))));
    assert_eq!(only(&transport).url, "https://search.example/mcp");
}

async fn vector() {
    let transport = fixture(
        200,
        r#"{"retrievalResults":[{"content":{"text":"match"},"score":1}]}"#,
    );
    let call = vector_retrieve::Operation {
        vector_store_id: "KB123",
        query: &SearchQuery::Text("find".to_owned()),
        optional: &SearchOptionalParams {
            max_num_results: Some(2),
            filters: None,
            ranking_options: None,
            rewrite_query: None,
        },
        litellm_params: &serde_json::from_str(r#"{"aws_region_name":"us-east-1"}"#).unwrap(),
        extra_body: None,
        api_base: None,
        configured_endpoint: None,
        environment_endpoint: None,
        aws_region_name: Some("us-east-1"),
        environment_region_name: None,
        environment_region: None,
        headers: BTreeMap::new(),
        signing_params: serde_json::from_str(r#"{"aws_region_name":"us-east-1"}"#).unwrap(),
        api_key: None,
        configured_bearer: None,
        credentials: Probe::identity(),
        region_inputs: RegionInputs::default(),
        now: UNIX_EPOCH,
        deadline: Duration::from_secs(3),
    };
    let result = invoke(Operation::Vector(Box::pin(call.run(&transport))))
        .await
        .unwrap();
    assert!(
        matches!(result,Output::Interactive(value) if matches!(*value,Interactive::VectorRetrieve(_)))
    );
    let request = only(&transport);
    assert!(request.url.ends_with("/knowledgebases/KB123/retrieve"));
}
