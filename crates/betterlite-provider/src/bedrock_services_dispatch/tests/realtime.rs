#![cfg(test)]
use super::super::{
    DispatchError, Operation, dispatch,
    fixtures::{Fixture, Images, Probe},
};
use crate::{
    bedrock_interactive_dispatch::{error::BedrockInteractiveError, realtime_bridge},
    bedrock_other_dispatch::test_support::source::Source,
};
use betterlite_bedrock::{
    agentcore_stream::IdSource,
    aws_settings::{AuthParams, sources::Credentials},
    credentials::error::CredentialError,
    realtime_events::{
        client::{ClientError, RealtimeClientWebSocket},
        scope::EventScope,
        stream::StreamError,
    },
    realtime_transport::{
        error::ProviderClass,
        prepare::RealtimeCredentials,
        runtime::{RealtimeClient, RealtimeRuntime, RuntimeConfig},
        session::RealtimeCall,
    },
    signing::target::RegionInputs,
};
use betterlite_config::{
    api::realtime_session_state::LoggedEventTypes, sections::bedrock_settings::AwsSettings,
};
use betterlite_core::api::realtime_session_state::logging::{
    RealtimeLogging, SessionInput, SuccessWork,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use std::{future::ready, io};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
#[error("socket refused")]
struct Socket;
impl ProviderClass for Socket {
    fn provider_class_name(&self) -> Option<&str> {
        Some("WebSocketError")
    }
    fn provider_message(&self) -> Option<&str> {
        Some("socket refused")
    }
}
impl RealtimeRuntime for Socket {
    type Error = Self;
    fn connect(
        &self,
        _config: RuntimeConfig,
    ) -> impl Future<Output = Result<Box<dyn RealtimeClient<Error = Self>>, StreamError<Self>>> + Send
    {
        ready(Err(StreamError {
            message: "open failed".to_owned(),
            source: Some(Self),
        }))
    }
}
impl RealtimeCredentials for Socket {
    fn resolve(
        &self,
        _settings: &AwsSettings,
        _region: &str,
    ) -> impl Future<Output = Result<Option<Credentials>, CredentialError>> + Send {
        ready(Ok(Some(Probe::identity())))
    }
}
#[async_trait::async_trait]
impl RealtimeClientWebSocket for Socket {
    type Error = io::Error;
    async fn receive_text(&self) -> Result<String, ClientError<io::Error>> {
        panic!("not connected")
    }
    async fn send_text(&self, _data: String) -> Result<(), ClientError<io::Error>> {
        Ok(())
    }
    async fn close(&self, _code: u16, _reason: Option<String>) {}
}
impl RealtimeLogging for Socket {
    fn pre_call(&self, _input: &SessionInput<'_>, _api_key: &str) {}
    fn record_model_call_detail(&self, _key: &str, _value: Json) {}
    fn dispatch_success_handlers(&self, _messages: &[IndexMap<String, Json>]) -> SuccessWork {
        Box::pin(async {})
    }
}
impl IdSource for Socket {
    fn next_id(&self) -> Uuid {
        Uuid::nil()
    }
}
pub(super) async fn open() {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut scope = EventScope {
        pending_session_update: Json::Text(r#"{"type":"session.update","session":{}}"#.to_owned()),
        session_committed: Json::Null,
        committed_failure: Json::Null,
    };
    let session = RealtimeCall {
        model: "amazon.nova-sonic-v1:0",
        client: &Socket,
        logging: &Socket,
        logging_worker: None,
        api_base: None,
        aws_bedrock_runtime_endpoint: None,
        aws_region_name: Some("us-east-1"),
        auth: AuthParams::default(),
        region_inputs: RegionInputs::default(),
        scope: &mut scope,
        ids: &Socket,
        redactor: &redactor,
        logged_types: &LoggedEventTypes::Default,
        trace_id: "trace",
    };
    let operation =
        Operation::<Probe, Probe, _>::Realtime(realtime_bridge::session(&Socket, &Socket, session));
    let failure = dispatch(
        operation,
        &Source::new(Probe::identity()),
        &Fixture::default(),
        Images::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(failure,DispatchError::Interactive(error) if matches!(*error,BedrockInteractiveError::RealtimeBridge(_)))
    );
}
