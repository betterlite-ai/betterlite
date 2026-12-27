#![cfg(test)]

use std::future::{Future, ready};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_mcp::client::sdk_runtime::handler::{ElicitationRequest, ServerRequestHandlers};
use betterlite_mcp::request_context::McpContext;
use betterlite_server_mcp::mcp::auth_user::McpAuthFields;
use betterlite_server_mcp::mcp::gateway_server::init_options::InitOverrides;
use betterlite_server_mcp::mcp::gateway_server::{GatewayServer, OperationsPort};
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError;
use betterlite_server_mcp::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use betterlite_server_mcp::mcp::ops_gateway::results::{GatewayResult, ListToolsResult};
use betterlite_server_mcp::mcp::session_auth::SessionAuth;
use futures_util::future::join;
use futures_util::stream::poll_fn;
use rmcp::model::{
    CallToolRequestParams, ClientConfig, ClientJsonRpcMessage, ElicitRequestParams, ElicitResult,
    ElicitationAction, ErrorData, Implementation, ProtocolVersion, RequestId, ServerJsonRpcMessage,
};
use rmcp::service::{OriginatingRequestId, RequestContext, RunningService};
use rmcp::{ClientHandler, RoleClient, RoleServer, ServerHandler as _, ServiceExt as _};
use rstest::rstest;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::time::{Instant, timeout};
use tokio_util::sync::{CancellationToken, PollSender};

use super::handlers;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

struct Tools {
    state: Arc<ServerState>,
    prepared: Sender<ServerRequestHandlers>,
}

#[async_trait]
impl OperationsPort for Tools {
    async fn execute(
        &self,
        operation: GatewayOperation,
        _context: &OperationContext,
        _host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError> {
        let callbacks = Box::pin(handlers(&self.state, None, &[])).await;
        self.prepared.try_send(callbacks).unwrap();
        if let GatewayOperation::CallTool(call) = operation {
            assert_eq!(call.name, "ask");
            let reply = serde_json::from_str(r#"{"content":[],"isError":false}"#).unwrap();
            return Ok(GatewayResult::ToolCall(reply));
        }
        assert!(matches!(operation, GatewayOperation::ListTools));
        Ok(GatewayResult::ListTools(ListToolsResult {
            tools: Vec::new(),
            next_cursor: None,
            meta: None,
        }))
    }
}

struct Host(&'static str);

impl ClientHandler for Host {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            serde_json::from_str(self.0).unwrap(),
            Implementation::new("downstream", "1.0"),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, ErrorData>> {
        assert_eq!(
            context.extensions.get::<OriginatingRequestId>(),
            Some(&OriginatingRequestId(RequestId::Number(39)))
        );
        let response = if let ElicitRequestParams::UrlElicitationParams {
            message,
            url,
            elicitation_id,
            ..
        } = request
        {
            assert_eq!(message, "login");
            assert_eq!(url, "https://idp.example.org");
            assert_eq!(elicitation_id, "signin");
            ElicitResult::new(ElicitationAction::Cancel)
        } else {
            let ElicitRequestParams::FormElicitationParams { message, .. } = request else {
                panic!("unexpected downstream request");
            };
            assert_eq!(message, "who");
            ElicitResult::new(ElicitationAction::Accept)
                .with_content(serde_json::from_str(r#"{"name":"Alice"}"#).unwrap())
        };
        ready(Ok(response))
    }
}

struct Connection {
    server: RunningService<RoleServer, GatewayServer<Tools>>,
    client: RunningService<RoleClient, Host>,
    prepared: Receiver<ServerRequestHandlers>,
    stall: CancellationToken,
}

async fn connect(capabilities: &'static str) -> Connection {
    let (prepared, receiver) = channel(1);
    let gateway = GatewayServer::new(
        Tools {
            state: state_for(&empty_config()),
            prepared,
        },
        SessionAuth::new(McpAuthFields::default()),
        InitOverrides::default(),
        McpContext::default(),
    );
    // Keep the extension that selects the initiating HTTP stream. It never appears in JSON.
    let (to_client, mut from_server) = channel::<ServerJsonRpcMessage>(1);
    let stall = CancellationToken::new();
    let stopped = stall.clone();
    let (to_server, mut from_client) = channel::<ClientJsonRpcMessage>(8);
    let server_io = (
        PollSender::new(to_client),
        poll_fn(move |cx| from_client.poll_recv(cx)),
    );
    let client_io = (
        PollSender::new(to_server),
        poll_fn(move |cx| {
            if stopped.is_cancelled() {
                Poll::Pending
            } else {
                from_server.poll_recv(cx)
            }
        }),
    );
    let serving_gateway = gateway.serve(server_io);
    let connecting_host = Host(capabilities).serve(client_io);
    let (serving, connected) = Box::pin(join(serving_gateway, connecting_host)).await;
    Connection {
        server: serving.unwrap(),
        client: connected.unwrap(),
        prepared: receiver,
        stall,
    }
}

const FORM: &str = r#"{"mode":"form","message":"who","requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}}"#;
const URL: &str =
    r#"{"mode":"url","message":"login","url":"https://idp.example.org","elicitationId":"signin"}"#;

#[rstest]
#[case::form(
    r#"{"elicitation":{"form":{}}}"#,
    FORM,
    ElicitationAction::Accept,
    false
)]
#[case::url(r#"{"elicitation":{"url":{}}}"#, URL, ElicitationAction::Cancel, false)]
#[case::no_url(
    r#"{"elicitation":{"form":{}}}"#,
    URL,
    ElicitationAction::Decline,
    false
)]
#[case::no_form(
    r#"{"elicitation":{"url":{}}}"#,
    FORM,
    ElicitationAction::Decline,
    false
)]
#[case::not_negotiated("{}", FORM, ElicitationAction::Decline, false)]
#[case::tool_call(
    r#"{"elicitation":{"form":{}}}"#,
    FORM,
    ElicitationAction::Accept,
    true
)]
#[tokio::test]
async fn captures_negotiated_peer(
    #[case] capabilities: &'static str,
    #[case] message: &str,
    #[case] expected: ElicitationAction,
    #[case] call: bool,
) {
    let Connection {
        server,
        client,
        mut prepared,
        ..
    } = Box::pin(connect(capabilities)).await;
    let operation = RequestContext::new(RequestId::Number(39), server.peer().clone());
    if call {
        server
            .service()
            .call_tool(CallToolRequestParams::new("ask"), operation)
            .await
            .unwrap();
    } else {
        server.service().list_tools(None, operation).await.unwrap();
    }
    let callbacks = prepared.try_recv().unwrap();
    // The SDK runs the reply after the operation that built the upstream client left its scope.
    let request: ElicitationRequest = serde_json::from_str(message).unwrap();
    let answer = callbacks
        .elicitation
        .unwrap()
        .respond(request)
        .await
        .unwrap();
    assert_eq!(answer.action, expected);
    if expected == ElicitationAction::Accept {
        assert_eq!(answer.content.unwrap()["name"], "Alice");
    } else {
        assert!(answer.content.is_none());
    }
    server.cancel().await.unwrap();
    client.cancel().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stalled_peer_declines_on_time() {
    let mut connection = Box::pin(connect(r#"{"elicitation":{"form":{}}}"#)).await;
    let operation = RequestContext::new(RequestId::Number(39), connection.server.peer().clone());
    connection
        .server
        .service()
        .list_tools(None, operation)
        .await
        .unwrap();
    let responder = connection.prepared.try_recv().unwrap().elicitation.unwrap();
    // The request fills the only slot, so the SDK cannot send its timeout cancellation.
    connection.stall.cancel();
    let request = serde_json::from_str(FORM).unwrap();
    let start = Instant::now();
    let answer = timeout(Duration::from_secs(61), responder.respond(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.action, ElicitationAction::Decline);
    assert!(start.elapsed() >= Duration::from_secs(60));
    connection.client.cancel().await.unwrap();
    connection.server.cancel().await.unwrap();
}
