use super::Routes;
use super::attempt::RealtimeAttempt;
use super::resources::Resources;
use super::socket::Client;
use crate::app::inference::router_calls::websocket_executors::websocket;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::rewrites::resolve_call_id;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use axum::extract::ws::WebSocket;
use axum::http::{HeaderMap, HeaderValue, request::Parts};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::realtime_backend_relay::relay::FAILURE_LOGGED_KEY;
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, ClientSlot, client_wants_beta,
};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;
use betterlite_core::api::realtime_websocket_route::{Cleanup, Failure, Query};
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex as StateLock};
use tokio::sync::Mutex;
use tokio::sync::OnceCell;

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
                self.forward(&mut client, output, projected).await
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

    fn prepare(
        &mut self,
        query: &IndexMap<String, String>,
    ) -> BoxFuture<'_, Result<PreCallOutput, PreCallError>> {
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
        self.routes.pre_call.pre_call(input)
    }

    async fn forward(
        &self,
        client: &mut ClientSlot,
        output: PreCallOutput,
        query: IndexMap<String, String>,
    ) -> Cleanup {
        let server = &self.routes.server;
        let provider = match &self.routes.provider {
            Ok(active) => Arc::clone(active),
            Err(error) => {
                Failure::Internal(&error.to_string(), Some(&server.executor.redactor))
                    .notify(client)
                    .await;
                return Cleanup::Unlogged;
            }
        };
        let redactor = (!provider.disable_redaction).then_some(&server.executor.redactor);
        let key = &self.resources.key;
        let attempt = RealtimeAttempt {
            server: Arc::clone(server),
            provider,
            client: client.handle.clone(),
            key: key.clone(),
            query,
            client_sent_beta: client_wants_beta(&client.handle.scope),
            bedrock_scope: Arc::default(),
            gone: OnceCell::new(),
        };
        let logging = Arc::new(StateLock::new(output.logging));
        let walk = websocket(server, key, output.data, Arc::clone(&logging), attempt);
        if let Err(error) = Box::pin(walk).await {
            Failure::Internal(&error.message, redactor)
                .notify(client)
                .await;
        }
        let Ok(state) = logging.lock() else {
            return Cleanup::Unlogged;
        };
        let details = &state.model_call_details;
        Cleanup::logged(
            details.get(SUCCESS_LOGGED_KEY).cloned(),
            details.get(FAILURE_LOGGED_KEY).cloned(),
        )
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

mod tests;
