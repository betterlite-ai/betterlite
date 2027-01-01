use super::Routes;
use super::provider::{Provider, RelayError};
use super::resources::Resources;
use super::socket::Client;
use crate::app::inference::router_routing::realtime::request_calls;
use crate::app::inference::router_routing::selection::{DialCall, served};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::resolve_call_id;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use axum::extract::ws::WebSocket;
use axum::http::{HeaderMap, HeaderValue, request::Parts};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::realtime_backend_relay::relay::FAILURE_LOGGED_KEY;
use betterlite_core::api::realtime_backend_transport::error::DialError;
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, ClientSlot, client_wants_beta,
};
use betterlite_core::api::realtime_connect::{RealtimeConnectCall, RealtimeConnectParams};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;
use betterlite_core::api::realtime_websocket_route::{Cleanup, Failure, Query};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::realtime_websocket_session::error::RealtimeSessionError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::Mutex;

// the selected row's transport, as the generic call merges the row's litellm_params into the kwargs
#[derive(Deserialize)]
struct RowTransport {
    api_base: Option<String>,
    api_version: Option<String>,
    azure_ad_token: Option<SecretString>,
    timeout: Option<f64>,
    realtime_protocol: Option<String>,
}

#[derive(Deserialize)]
struct KwargsToken {
    azure_ad_token: Option<SecretString>,
}

pub(super) struct Session {
    pub(super) routes: Arc<Routes>,
    pub(super) resources: Resources,
    pub(super) request: Parts,
    pub(super) query: Query,
    pub(super) model: String,
}

impl Session {
    pub(super) async fn run(mut self, socket: WebSocket) {
        let handle = ClientHandle {
            socket: Arc::new(Mutex::new(Box::new(Client(socket)))),
            scope: scope(&self.request.headers),
        };
        let mut client = ClientSlot { handle };
        let projected = self.routes.templates.project(&self.query);
        let prepared = self.prepare(&projected).await;
        self.resources.pending = Some(Cleanup::Unlogged);
        let cleanup = match prepared {
            Ok(output) => {
                self.resources.call_id = Some(output.logging.litellm_call_id.clone());
                self.forward(&mut client, output, &projected).await
            }
            Err(error) => {
                let message = match error.failure {
                    PreCallFailure::Proxy(proxy) => proxy.message,
                    PreCallFailure::RateLimited(limit) => limit.message,
                    PreCallFailure::Http { detail, .. } => detail
                        .as_str()
                        .map_or_else(|| detail.to_string(), str::to_owned),
                };
                Failure::Guardrail(&message).notify(&mut client).await;
                Cleanup::Unlogged
            }
        };
        self.resources.finish(cleanup).await;
    }

    async fn prepare(
        &mut self,
        query: &IndexMap<String, String>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = Object::new();
        data.insert("model".to_owned(), JsonValue::String(self.model.clone()));
        let params = query
            .iter()
            .map(|(key, value)| (key.clone(), JsonValue::String(value.clone())))
            .collect();
        data.insert("query_params".to_owned(), JsonValue::Object(params));
        if let Some(guardrails) = self.query.take_guardrails() {
            data.insert("guardrails".to_owned(), JsonValue::from(guardrails));
        }
        let parts = &mut self.request;
        // Keep the limiter's stash reachable even when pre_call is cancelled before returning its logging state.
        let name = "x-litellm-call-id";
        let id = resolve_call_id(
            parts
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok()),
        );
        if let Ok(value) = HeaderValue::from_str(&id) {
            parts.headers.insert(name, value);
        }
        self.resources.call_id = Some(id);
        let input = PreCallInput {
            data,
            request: parts,
            key: &self.resources.key,
            route_type: RouteType::Realtime,
            version: None,
            model: Some(&self.model),
            skip_guardrails: false,
        };
        self.routes.pre_call.pre_call(input).await
    }

    async fn forward(
        &self,
        client: &mut ClientSlot,
        output: PreCallOutput,
        query: &IndexMap<String, String>,
    ) -> Cleanup {
        let result = match &self.routes.provider {
            Ok(provider) => {
                self.dispatch(provider, client.handle.clone(), output, query)
                    .await
            }
            Err(error) => {
                self.internal(client, error).await;
                return Cleanup::Unlogged;
            }
        };
        match result {
            Ok((cleanup, Ok(()))) => cleanup,
            Ok((
                cleanup,
                Err(RealtimeSessionError::Dial(DialError::InvalidStatus { status_code, .. })),
            )) => {
                Failure::Refused(status_code).notify(client).await;
                cleanup
            }
            Ok((cleanup, Err(error))) => {
                self.internal(client, &RelayError::Session(error)).await;
                cleanup
            }
            Err(error) => {
                self.internal(client, &error).await;
                Cleanup::Unlogged
            }
        }
    }

    async fn internal(&self, client: &mut ClientSlot, error: &RelayError) {
        let disabled = self
            .routes
            .provider
            .as_ref()
            .is_ok_and(|provider| provider.disable_redaction);
        let redactor = (!disabled).then_some(&self.routes.server.executor.redactor);
        Failure::Internal(&error.to_string(), redactor)
            .notify(client)
            .await;
    }

    async fn dispatch(
        &self,
        provider: &Provider,
        client: ClientHandle,
        output: PreCallOutput,
        query: &IndexMap<String, String>,
    ) -> Result<(Cleanup, Result<(), RealtimeSessionError>), RelayError> {
        let server = &self.routes.server;
        let (deployment, params) = Box::pin(self.connect_setup(&output.data)).await?;
        let mut logged = output.logging.litellm_params.clone();
        let info = JsonObject::from([("id".to_owned(), Json::Text(deployment.model_id.clone()))]);
        logged.insert("model_info".to_owned(), Json::Object(info));
        let call = RealtimeConnectCall {
            model: &deployment.litellm_model,
            params: &params,
            query_params: Some(query),
            client: None,
            client_sent_beta: client_wants_beta(&client.scope),
            litellm_params: &logged,
        };
        let (logging, result) =
            Box::pin(provider.run(server, client, output.logging, &call)).await?;
        let cleanup = Cleanup::logged(
            logging.detail(SUCCESS_LOGGED_KEY),
            logging.detail(FAILURE_LOGGED_KEY),
        );
        Ok((cleanup, result))
    }

    // route_request's plan and the router's pick, then the connect params: _arealtime reads {**row, **kwargs}, so a token the router's defaults put in the kwargs wins over the row's
    async fn connect_setup(
        &self,
        data: &Object,
    ) -> Result<(ChatDeployment, RealtimeConnectParams), RelayError> {
        let server = &self.routes.server;
        let target = data.get("model").and_then(JsonValue::as_str);
        let calls = request_calls(server).await?;
        let dial = DialCall {
            route_type: "_arealtime",
            model: target.unwrap_or(&self.model),
            data,
            caller: Some(&self.resources.key),
        };
        let picked = Box::pin(served(server, &calls, dial)).await?;
        let row = serde_json::to_value(&picked.row.litellm_params)?;
        let mut transport: RowTransport = serde_json::from_value(row)?;
        let kwargs: KwargsToken = serde_json::from_value(serde_json::to_value(&picked.request)?)?;
        transport.azure_ad_token = kwargs.azure_ad_token.or(transport.azure_ad_token);
        let params = self.parameters(data, &picked.deployment, &transport)?;
        Ok((picked.deployment, params))
    }

    fn parameters(
        &self,
        data: &Object,
        deployment: &ChatDeployment,
        row: &RowTransport,
    ) -> Result<RealtimeConnectParams, RelayError> {
        let mut params = connection_options(data)?;
        params.api_key.clone_from(&deployment.api_key);
        if params.api_base.is_none() {
            params.api_base.clone_from(&row.api_base);
        }
        params.api_version.clone_from(&row.api_version);
        params.azure_ad_token.clone_from(&row.azure_ad_token);
        params.timeout = params.timeout.or(row.timeout);
        params.realtime_protocol.clone_from(&row.realtime_protocol);
        params.user_api_key_dict = Some(serde_json::from_value(serde_json::to_value(
            &self.resources.key,
        )?)?);
        params.vertex_project.clone_from(&deployment.vertex_project);
        params
            .vertex_location
            .clone_from(&deployment.vertex_location);
        params.vertex_credentials = deployment
            .vertex_credentials
            .as_ref()
            .map(|value| Json::Text(value.expose_secret().to_owned()));
        Ok(params)
    }
}

fn scope(headers: &HeaderMap) -> WebSocketScope {
    let pairs = headers
        .iter()
        .map(|(name, value)| {
            let text = value.as_bytes().iter().copied().map(char::from).collect();
            (name.to_string(), text)
        })
        .collect();
    WebSocketScope { headers: pairs }
}

fn connection_options(data: &Object) -> Result<RealtimeConnectParams, serde_json::Error> {
    let options = [
        "user",
        "guardrails",
        "metadata",
        "litellm_metadata",
        "api_base",
        "timeout",
    ]
    .into_iter()
    .filter_map(|field| Some((field.to_owned(), data.get(field)?.clone())))
    .collect();
    serde_json::from_value(JsonValue::Object(options))
}

mod tests;
