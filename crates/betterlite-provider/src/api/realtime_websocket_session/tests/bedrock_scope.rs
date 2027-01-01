use std::sync::Arc;

use async_trait::async_trait;
use betterlite_bedrock::realtime_events::stream::{
    BedrockBidirectionalStream, BedrockInputStream, BedrockOutputChunk, BedrockOutputStream,
    ClosableBedrockRuntimeClient, StreamError,
};
use betterlite_bedrock::realtime_transport::runtime::RealtimeClient;
use betterlite_core::api::realtime_connect::{Branch, RealtimeConnection};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_models::decisions::Json;
use tokio::time::timeout;

use super::RealtimeSessionError;
use super::support::{
    Fixture, RecordingDialer, ReplySocket, TEST_TIMEOUT, TestConfig, TestRuntimeError, args,
    connect_params,
};
use crate::api::realtime_websocket_session::run_realtime_session;

fn fixture() -> Fixture {
    Fixture::new(
        Arc::new(RecordingDialer::default()),
        String::new(),
        WebSocketScope::default(),
    )
}

fn connection() -> RealtimeConnection<TestConfig> {
    let mut params = connect_params();
    params.aws_region_name = Some("us-east-1".to_owned());
    RealtimeConnection {
        args: args("amazon.nova-sonic-v1:0", None, None),
        branch: Branch::Bedrock(Box::new(params)),
    }
}

#[tokio::test]
async fn missing_credentials_keeps_401() {
    let mut session = fixture();
    session.resolver.missing = true;
    let error = run_realtime_session(connection(), &session.configs, session.deps())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RealtimeSessionError::Bedrock {
            status: Some(401),
            ..
        }
    ));
    assert!(session.runtime.regions().is_empty());
}

#[tokio::test]
async fn committed_failure_keeps_400() {
    let session = fixture();
    let deps = session.deps();
    {
        let mut scope = deps.bedrock_scope.lock().await;
        scope.commit();
        scope.record_failure("lost stream".to_owned());
    }
    let error = run_realtime_session(connection(), &session.configs, deps)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        RealtimeSessionError::Bedrock {
            status: Some(400),
            ..
        }
    ));
    assert!(
        error
            .to_string()
            .ends_with("The committed stream failed with: lost stream")
    );
    assert!(session.resolver.regions().is_empty());
}

#[tokio::test]
async fn replays_unacked_update() {
    let mut session = fixture();
    let update = r#"{"type":"session.update","session":{}}"#;
    session.runtime.stream = Some(Stream::Fail);
    let first = session.deps();
    *first.client.socket.lock().await = Box::new(ReplySocket::new(
        Arc::clone(&session.socket_log),
        vec![update.to_owned()],
    ));
    let scope = Arc::clone(&first.bedrock_scope);
    timeout(
        TEST_TIMEOUT,
        run_realtime_session(connection(), &session.configs, first),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        scope.lock().await.pending_session_update,
        Json::Text(update.to_owned())
    );
    session.runtime.stream = Some(Stream::Accept);
    let mut next = session.deps();
    next.bedrock_scope = Arc::clone(&scope);
    timeout(
        TEST_TIMEOUT,
        run_realtime_session(connection(), &session.configs, next),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(scope.lock().await.session_committed, Json::Bool(true));
    let log = session.socket_log.lock().unwrap();
    assert_eq!(log.sent.len(), 2);
    assert!(log.sent[0].contains("session.created"));
    assert!(log.sent[1].contains("session.updated"));
}

#[derive(Clone, Copy)]
pub(super) enum Stream {
    Fail,
    Accept,
}

#[async_trait]
impl RealtimeClient for Stream {
    type Error = TestRuntimeError;
    fn closable(&self) -> &dyn ClosableBedrockRuntimeClient<Error = TestRuntimeError> {
        self
    }
    async fn invoke(
        &self,
        _model: &str,
    ) -> Result<
        Box<dyn BedrockBidirectionalStream<Error = TestRuntimeError>>,
        StreamError<TestRuntimeError>,
    > {
        Ok(Box::new(*self))
    }
}

#[async_trait]
impl ClosableBedrockRuntimeClient for Stream {
    type Error = TestRuntimeError;
    async fn close(&self) -> Result<(), StreamError<TestRuntimeError>> {
        Ok(())
    }
}

#[async_trait]
impl BedrockInputStream for Stream {
    type Error = TestRuntimeError;
    async fn send(&self, _frame: Json) -> Result<(), StreamError<TestRuntimeError>> {
        Ok(())
    }
    async fn close(&self) -> Result<(), StreamError<TestRuntimeError>> {
        Ok(())
    }
}

#[async_trait]
impl BedrockBidirectionalStream for Stream {
    type Error = TestRuntimeError;
    fn input_stream(&self) -> &dyn BedrockInputStream<Error = TestRuntimeError> {
        self
    }
    async fn await_output(
        &self,
    ) -> Result<
        (Json, Box<dyn BedrockOutputStream<Error = TestRuntimeError>>),
        StreamError<TestRuntimeError>,
    > {
        match self {
            Self::Fail => Err(StreamError {
                message: "no ack".to_owned(),
                source: None,
            }),
            Self::Accept => Ok((Json::Null, Box::new(*self))),
        }
    }
}

#[async_trait]
impl BedrockOutputStream for Stream {
    type Error = TestRuntimeError;
    async fn receive(
        &self,
    ) -> Result<Option<Box<dyn BedrockOutputChunk>>, StreamError<TestRuntimeError>> {
        Ok(None)
    }
}
