pub(super) mod registration;

use std::mem;
use std::sync::{Arc, PoisonError};

use super::cached::Served;
use super::vertex;
use crate::app::inference::router_routing::single::unrouted;
use crate::route_read_through::ModelReadThrough;
use crate::server::chat_setup::provider_call::Runtimes;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::embedding::{
    self, EmbeddingCall, EmbeddingCallInput as Input, WireResponse,
};
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::provider::Provider;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::router_observations::logged::request_facts;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;
use tokio::sync::OnceCell;

use super::cached::{embedding_attempt, selected_input_type};
use super::routed::{EmbeddingStep, not_found};
use super::stepped::expanded;
use super::vertex::{Selected, Settings};
use super::wildcard::WildcardError;
use super::{EmbeddingState, failed_route, parse_request, serve};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::text_executors::{
    Answer, EMBEDDING, INVALID_ROW, Output, ProviderCall, failed,
};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::CallFailure;
use crate::state::ServerState;

pub(super) type SelectedRoute = (ChatDeployment, Option<String>);

impl ProviderCall<'_> {
    pub(crate) async fn embed(&mut self) -> Result<Answer, GenericError> {
        let encoded =
            serde_json::to_vec(&self.fields).map_err(|error| failed(500, &error.to_string()))?;
        let parsed = parse_request(&encoded).map_err(|error| failed(400, &error.to_string()))?;
        let server = &self.server;
        let context = Context::current();
        let http = self.intake.and_then(|_| context.get::<EmbeddingStep>());
        let mut state = http.map_or_else(
            || {
                embedding_state(
                    Arc::clone(&server.executor),
                    server.shared.cache_reinit.deps.vertex.clone(),
                    None,
                    server.embedding_runtimes(),
                )
            },
            |step| step.state.clone(),
        );
        let data = http.map_or(&self.fields, |step| &step.data);
        let settings = self.settings(data)?.map(|(deployment, config)| {
            self.row = deployment;
            config
        });
        let task = bind(&mut state, server, &self.row, settings, data)?;
        let route = (self.row.clone(), task);
        let attempt = if http.is_some() {
            embedding_attempt(&state, server, &route, data).await
        } else {
            None
        };
        let id = resolve_call_id(self.intake.map(|sent| sent.id.as_str()));
        let served = Box::pin(serve(&state, parsed, &self.row, (&id, None), attempt))
            .await
            .map_err(|error| self.failure(error, http))?;
        self.answer(served, http)
    }

    fn failure(
        &self,
        error: CallFailure<DispatchError>,
        http: Option<&EmbeddingStep>,
    ) -> GenericError {
        match error {
            CallFailure::Call(source) => {
                let raised = failed_route(source, &self.server.executor.redactor);
                let mut failure = failed(raised.failure.status, &raised.message);
                if let Some(headers) = &raised.upstream_headers {
                    failure = failure.with_response_headers(ResponseHeaders::from(headers));
                }
                if let Some(step) = http {
                    let mut result = step.result.lock().unwrap_or_else(PoisonError::into_inner);
                    result.failure = Some((self.row.model_id.clone(), raised));
                }
                failure
            }
            CallFailure::Hook(source) => failed(500, &source.to_string()),
        }
    }

    fn answer(
        &self,
        mut served: Served,
        http: Option<&EmbeddingStep>,
    ) -> Result<Answer, GenericError> {
        let body = converted(WireResponse::from(&served.answer.response))?;
        if let Some(step) = http {
            let projected = (Provider::slug(&self.row) == "azure_ai")
                .then(|| mem::take(&mut served.answer.upstream_headers));
            let mut result = step.result.lock().unwrap_or_else(PoisonError::into_inner);
            result.served = Some((served.logged, projected));
        }
        Ok(Answer {
            output: Output::Message(body),
            headers: served.answer.upstream_headers,
            time: served.answer.upstream_time,
            hidden: HiddenParams::new(),
        })
    }

    // Resolve provider defaults from the registration of the selected deployment.
    fn settings(&self, data: &JsonMap) -> Result<Option<(ChatDeployment, Settings)>, GenericError> {
        let args = &self.request.args;
        let facts = request_facts(args);
        let (Some(router), Some(id)) = (self.server.shared.router.get(), facts.deployment_id)
        else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let auth = self.request.caller.as_deref();
        let authority = Authority {
            team_id: auth.and_then(team_id),
            proxy_admin: auth.is_some_and(auth_is_proxy_admin),
        };
        let model = facts
            .model_group
            .or_else(|| data.get("model").and_then(|v| v.as_str()))
            .unwrap_or(&self.row.model_group);
        let lookup = LookupRequest {
            model,
            authority,
            specific_deployment: false,
        };
        let catalog = (&*router, &*snapshot, &*indexes);
        let (selected, source) =
            registration::registered(&self.server, catalog, &lookup, id, args)?;
        let (deployment, settings) =
            expanded(&self.server, &selected, &source).map_err(|error| {
                if let WildcardError::Row(cause) = error {
                    let redactor = &self.server.executor.redactor;
                    tracing::warn!(cause = %redactor.redact_internal_details(&cause.to_string()));
                    failed(500, INVALID_ROW)
                } else {
                    failed(400, &error.to_string())
                }
            })?;
        Ok(Some((deployment, settings)))
    }
}

pub(super) fn bind(
    state: &mut EmbeddingState,
    server: &Arc<ServerState>,
    row: &ChatDeployment,
    settings: Option<Settings>,
    data: &JsonMap,
) -> Result<Option<String>, GenericError> {
    let log = Arc::new(TracingCallLog);
    state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
    let Some(mut settings) = settings else {
        return Ok(None);
    };
    let value = data.get("mock_response").cloned().unwrap_or_default();
    let client = serde_json::from_value::<Option<_>>(value)
        .map_err(|_| failed(400, "Invalid mock_response"))?;
    settings.mock = client.or(settings.mock);
    let conflicts = Adapter::select(row, &state.executor.model_cost)
        .filter(|(adapter, _)| matches!(adapter, Adapter::Bedrock))
        .map(|(_, backend)| {
            settings.defaults.bedrock_overrides(backend, &|name| {
                data.get(name).is_some_and(|item| !item.is_null())
            })
        });
    let input_type = selected_input_type(row, &settings.defaults);
    let selected = Selected(state.clone(), Arc::clone(server), settings);
    state.calls = match conflicts {
        None | Some((false, false)) => Arc::new(selected),
        Some(other) => Arc::new(Bedrock(selected, other)),
    };
    Ok(input_type)
}

pub(super) async fn direct<'state>(
    state: &'state EmbeddingState,
    model: Option<&str>,
    id: &str,
) -> Result<&'state ChatDeployment, Box<Response>> {
    let read = state.read_through.as_deref();
    unrouted(&state.executor.deployments, model, read, EMBEDDING)
        .await
        .map_err(|missing| Box::new(not_found(state, missing, id)))
}

type Outcome = Result<embedding::EmbeddingResult, embedding::EmbeddingFailure>;
struct Bedrock(Selected, (bool, bool));

#[async_trait::async_trait]
impl EmbeddingCall for Bedrock {
    async fn embed(&self, call: Input<'_>) -> Outcome {
        let Self(selected, (format, dimensions)) = self;
        let request = &mut call.request.clone();
        request.encoding_format = request.encoding_format.filter(|_| !*format);
        request.dimensions = request.dimensions.filter(|_| !*dimensions);
        selected.embed(Input { request, ..call }).await
    }
}

pub(super) fn embedding_state(
    executor: Arc<ChatExecutor>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    runtimes: Runtimes<'_>,
) -> EmbeddingState {
    let calls = vertex::calls(Arc::clone(&executor), vertex.clone(), runtimes);
    let log = Arc::new(TracingCallLog);
    let rows = executor.deployments.clone();
    let dispatch = Arc::new(Dispatch::new(rows, Arc::new(NoRules), log));
    EmbeddingState {
        executor,
        calls,
        vertex,
        dispatch,
        workers: Arc::default(),
        policies: Arc::default(),
        read_through,
        step: Arc::new(OnceCell::new()),
        cache: Arc::new(OnceCell::new()),
        failure: Arc::new(OnceCell::new()),
    }
}
