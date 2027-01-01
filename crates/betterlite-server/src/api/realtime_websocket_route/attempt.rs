pub(crate) mod tests;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::realtime_events::scope::EventScope;
use betterlite_core::api::realtime_backend_transport::protocol::ClientHandle;
use betterlite_core::api::realtime_connect::{
    RealtimeConnectCall, RealtimeConnectError, RealtimeConnectParams,
};
use betterlite_core::api::realtime_contracts::error::RealtimeContractError;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

use super::provider::{Provider, RelayError};
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::realtime_executors::credential_order::load_credentials;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::app::inference::router_calls::websocket_executors::{
    WebsocketAttempt, WebsocketHandoffs, take_state,
};
use crate::state::ServerState;

pub(crate) struct RealtimeAttempt {
    pub(super) server: Arc<ServerState>,
    pub(super) provider: Arc<Provider>,
    pub(super) client: ClientHandle,
    pub(super) key: UserAPIKeyAuth,
    pub(super) query: IndexMap<String, String>,
    pub(super) client_sent_beta: bool,
    pub(super) bedrock_scope: Arc<Mutex<EventScope>>,
    pub(super) gone: OnceLock<ErrorClass>,
}

#[async_trait]
impl WebsocketAttempt for RealtimeAttempt {
    const NAME: &'static str = "_arealtime";
    fn handoff(entries: &WebsocketHandoffs) -> &UploadHandoff<Self> {
        &entries.realtime
    }

    async fn run(
        &self,
        mut args: RequestMap,
        picker: &dyn DeploymentPick,
        handle: &LoggingHandle,
    ) -> Result<(), ErrorClass> {
        if let Some(error) = self.gone.get() {
            return Err(error.clone());
        }
        load_credentials(&self.server, &mut args);
        let row = picker.pick(&args).map_err(|error| error.class)?;
        let mut params = parameters(&args, &row)?;
        params.user_api_key_dict = Some(converted(&self.key)?);
        let state = take_state(&self.server, &row.litellm_model, Self::NAME, handle)?;
        let logged = state.litellm_params.clone();
        let call = RealtimeConnectCall {
            model: &row.litellm_model,
            params: &params,
            query_params: Some(&self.query),
            client: None,
            client_sent_beta: self.client_sent_beta,
            litellm_params: &logged,
        };
        let (returned, result) = Box::pin(self.provider.run(self, state, &call, &handle.state))
            .await
            .ok_or_else(|| plain_error("realtime logging state was not returned"))?;
        handle.replace_state(returned)?;
        result.map_err(|error| classify(&error, &self.gone))
    }
}

fn classify(error: &RelayError, gone: &OnceLock<ErrorClass>) -> ErrorClass {
    let message = error.to_string();
    if let RelayError::Connect(RealtimeConnectError::Resolution(_)) = error {
        return ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(message, None, "")));
    }
    if let RelayError::Session(RealtimeSessionError::Bedrock {
        status: Some(status),
        ..
    }) = error
    {
        return ErrorClass::Api(Box::new(ApiDetails {
            status: *status,
            context: ErrorContext {
                message,
                model: None,
                provider: None,
                max_retries: None,
                num_retries: None,
                body_type: None,
                body_param: None,
                body_code: None,
            },
        }));
    }
    let class = plain_error(&message);
    if matches!(
        error,
        RelayError::Session(
            RealtimeSessionError::Close(_)
                | RealtimeSessionError::UnexpectedClose { .. }
                | RealtimeSessionError::Contract(RealtimeContractError::Socket(_))
        )
    ) {
        let _first = gone.set(class.clone());
    }
    class
}

fn parameters(
    args: &RequestMap,
    row: &ChatDeployment,
) -> Result<RealtimeConnectParams, ErrorClass> {
    let mut params = connection_options(args)?;
    if params.api_key.is_none() {
        params.api_key.clone_from(&row.api_key);
    }
    if params.vertex_project.is_none() && params.vertex_ai_project.is_none() {
        params.vertex_project.clone_from(&row.vertex_project);
    }
    if params.vertex_location.is_none() && params.vertex_ai_location.is_none() {
        params.vertex_location.clone_from(&row.vertex_location);
    }
    if params.vertex_credentials.is_none() && params.vertex_ai_credentials.is_none() {
        params.vertex_credentials = row
            .vertex_credentials
            .as_ref()
            .map(|value| Json::Text(value.expose_secret().to_owned()));
    }
    Ok(params)
}

const FIELDS: [&str; 39] = [
    "api_key",
    "vertex_project",
    "vertex_location",
    "user",
    "guardrails",
    "metadata",
    "litellm_metadata",
    "api_base",
    "api_version",
    "timeout",
    "headers",
    "extra_headers",
    "realtime_protocol",
    "generic_realtime_protocol",
    "generic_api_base",
    "generic_api_version",
    "azure_ad_token",
    "tenant_id",
    "client_id",
    "client_secret",
    "azure_username",
    "azure_password",
    "azure_scope",
    "vertex_ai_project",
    "vertex_ai_location",
    "vertex_ai_credentials",
    "vertex_credentials",
    "aws_region_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_role_name",
    "aws_session_name",
    "aws_profile_name",
    "aws_web_identity_token",
    "aws_sts_endpoint",
    "aws_bedrock_runtime_endpoint",
    "aws_external_id",
    "aws_session_tags",
];

pub(super) fn connection_options(args: &RequestMap) -> Result<RealtimeConnectParams, ErrorClass> {
    let options: RequestMap = FIELDS
        .into_iter()
        .filter_map(|field| Some((field.to_owned(), args.get(field)?.clone())))
        .collect();
    converted(options)
}
