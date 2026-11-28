use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_bedrock::aws_settings::AuthParams;
use betterlite_bedrock::realtime_events::client::{ClientError, RealtimeClientWebSocket};
use betterlite_bedrock::realtime_events::scope::EventScope;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::RealtimeRuntime;
use betterlite_bedrock::realtime_transport::session::RealtimeCall;
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_config::sections::bedrock_settings::SessionTagValue;
use betterlite_core::api::realtime_backend_transport::protocol::ClientHandle;
use betterlite_core::api::realtime_connect::{ConnectionArgs, RealtimeConnectParams};
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use betterlite_models::decisions::Json;

use super::RealtimeSessionDeps;
use super::error::RealtimeSessionError;
use crate::bedrock_interactive_dispatch::realtime_bridge;

// bedrock_realtime.async_realtime with B666's transport: the proxy client behind Bedrock's socket trait, and the params' region, auth and endpoint
pub(super) async fn run<CallbackError, Runtime, Resolver>(
    args: ConnectionArgs,
    mut params: RealtimeConnectParams,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let auth = auth_params(&mut params)?;
    let client = BedrockSocket {
        handle: deps.client.clone(),
    };
    let mut scope = EventScope::default();
    let call: RealtimeCall<'_, WebSocketError> = RealtimeCall {
        model: &args.model,
        client: &client,
        logging: deps.logging.logging.as_ref(),
        logging_worker: deps.logging.worker.as_deref(),
        api_base: args.api_base.as_deref(),
        aws_bedrock_runtime_endpoint: params.aws_bedrock_runtime_endpoint.as_deref(),
        aws_region_name: params.aws_region_name.as_deref(),
        auth,
        region_inputs: RegionInputs::default(),
        scope: &mut scope,
        ids: deps.ids.as_ref(),
        redactor: deps.redactor,
        logged_types: &deps.logged_event_types,
        trace_id: deps.logging_session_id,
    };
    realtime_bridge::session(deps.bedrock_runtime, deps.bedrock_credentials, call)
        .await
        .map(|_outcome| ())
        .map_err(|error| RealtimeSessionError::Session(Box::new(error)))
}

// boto3 receives the auth parameters as sent; the tag value keeps its JSON shape through serde
pub(super) fn auth_params(
    params: &mut RealtimeConnectParams,
) -> Result<AuthParams, RealtimeSessionError> {
    Ok(AuthParams {
        aws_access_key_id: params.aws_access_key_id.take(),
        aws_secret_access_key: params.aws_secret_access_key.take(),
        aws_session_token: params.aws_session_token.take(),
        aws_session_name: params.aws_session_name.take(),
        aws_profile_name: params.aws_profile_name.take(),
        aws_role_name: params.aws_role_name.take(),
        aws_web_identity_token: params.aws_web_identity_token.take(),
        aws_sts_endpoint: params.aws_sts_endpoint.take(),
        aws_external_id: params.aws_external_id.take(),
        aws_session_tags: session_tags(params.aws_session_tags.take())?,
    })
}

// The proxy's websocket behind Bedrock's client trait, so the bridge reads and closes the same socket the route answers
pub(super) struct BedrockSocket {
    pub(super) handle: ClientHandle,
}

#[async_trait]
impl RealtimeClientWebSocket for BedrockSocket {
    type Error = WebSocketError;

    async fn receive_text(&self) -> Result<String, ClientError<WebSocketError>> {
        self.handle
            .socket
            .lock()
            .await
            .receive_text()
            .await
            .map_err(|source| ClientError {
                message: source.message.clone(),
                source: Some(source),
            })
    }

    async fn send_text(&self, data: String) -> Result<(), ClientError<WebSocketError>> {
        self.handle
            .socket
            .lock()
            .await
            .send_text(&data)
            .await
            .map_err(|source| ClientError {
                message: source.message.clone(),
                source: Some(source),
            })
    }

    async fn close(&self, code: u16, reason: Option<String>) {
        drop(
            self.handle
                .socket
                .lock()
                .await
                .close(code, reason.as_deref())
                .await,
        );
    }
}

// boto3 receives the parameter dict as sent; the tag value keeps its JSON shape through serde
fn session_tags(raw: Option<Json>) -> Result<Option<SessionTagValue>, RealtimeSessionError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let encoded = serde_json::to_string(&value).map_err(RealtimeSessionError::SessionTags)?;
    serde_json::from_str(&encoded)
        .map(Some)
        .map_err(RealtimeSessionError::SessionTags)
}
