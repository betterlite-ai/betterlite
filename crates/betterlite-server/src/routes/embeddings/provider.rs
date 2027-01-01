pub(super) mod registration;

use std::mem;
use std::sync::{Arc, PoisonError};

use crate::app::inference::router_routing::single::unrouted;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::embedding::{
    self, EmbeddingCall, EmbeddingCallInput as Input, WireResponse,
};
use betterlite_openai::chat::{deployment::ChatDeployment, provider_error::rendered};
use betterlite_provider::provider::Provider;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::types::{Authority, LookupRequest};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::router_observations::logged::request_facts;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;

use super::cached::{Served, embedding_attempt, selected_input_type};
use super::routed::{EmbeddingStep, not_found, state_for_server};
use super::stepped::expanded;
use super::vertex::{Selected, Settings, startup_settings};
use super::wildcard::WildcardError;
use super::{
    EmbeddingError, EmbeddingFailure, EmbeddingState, HttpError, failed_route, parse_request, serve,
};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::text_executors::{
    Answer, EMBEDDING, INVALID_ROW, Output, ProviderCall, failed,
};
use crate::pre_call::rewrites::resolve_call_id;
use crate::routes::chat::call_hooks::CallFailure;
use crate::server::chat_setup::legacy_providers::Configured;
use crate::server::chat_setup::provider_call::embedding::{RowSource, credentials::Credentials};

pub(super) type SelectedRoute = (ChatDeployment, Option<String>);

impl ProviderCall<'_> {
    pub(crate) async fn embed(&mut self) -> Result<Answer, GenericError> {
        let encoded =
            serde_json::to_vec(&self.fields).map_err(|error| failed(500, &error.to_string()))?;
        let parsed = parse_request(&encoded).map_err(|error| failed(400, &error.to_string()))?;
        let settings = self.settings()?;
        let server = &self.server;
        let context = Context::current();
        let http = self.intake.and_then(|_| context.get::<EmbeddingStep>());
        let mut state = http.map_or_else(|| state_for_server(server), |step| step.state.clone());
        state.dispatch = self.attempt_dispatch();
        let task = self.bind(&mut state, settings)?;
        let route = (self.row.clone(), task);
        let attempt = if http.is_some() {
            embedding_attempt(&state, server, &route, &self.data).await
        } else {
            None
        };
        let id = resolve_call_id(self.intake.map(|sent| sent.id.as_str()));
        let served = Box::pin(serve(&state, parsed, &self.row, &id, attempt))
            .await
            .map_err(|error| self.failure(error, http))?;
        self.answer(served, http)
    }

    fn failure(
        &self,
        error: CallFailure<DispatchError>,
        http: Option<&EmbeddingStep>,
    ) -> GenericError {
        let source = match error {
            CallFailure::Call(dispatch) => dispatch,
            CallFailure::Hook(hook) => return failed(500, &hook.to_string()),
        };
        let timeout = matches!(
            source,
            DispatchError::DeadlineExpired { .. }
                | DispatchError::Embedding {
                    source: EmbeddingFailure::Route(EmbeddingError::Http {
                        source: HttpError::Timeout
                    })
                }
        );
        let mut raised = failed_route(source, &self.server.executor.redactor);
        let mut failure = if timeout {
            let deadline = failed(408, &raised.message);
            raised.failure = rendered(&deadline.class());
            deadline
        } else {
            self.provider_error(raised.failure.status, &raised.message)
        };
        if let Some(headers) = &raised.upstream_headers {
            failure = failure.with_response_headers(ResponseHeaders::from(headers));
        }
        if let Some(step) = http {
            let mut result = step.result.lock().unwrap_or_else(PoisonError::into_inner);
            result.failure = Some((self.row.model_id.clone(), self.row.timeout_seconds, raised));
        }
        failure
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
        let answer = served.answer;
        let hidden = self.hidden(&answer.upstream_headers, answer.upstream_time);
        Ok((Output::Message(body), hidden))
    }

    // Resolve provider defaults from the registration of the selected deployment.
    fn settings(&mut self) -> Result<Option<Settings>, GenericError> {
        let args = &self.request.args;
        let facts = request_facts(args);
        let Some(id) = facts.deployment_id else {
            return Ok(None);
        };
        let Some(router) = self.server.shared.router.get() else {
            return Ok(startup_settings(&self.server, &self.row));
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let auth = self.request.caller.as_deref();
        let authority = Authority {
            team_id: auth.and_then(team_id),
            proxy_admin: auth.is_some_and(auth_is_proxy_admin),
        };
        let lookup = LookupRequest {
            model: facts.model_group.unwrap_or(&self.row.model_group),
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
        self.row.provider = deployment.provider;
        self.row.litellm_model = deployment.litellm_model;
        Ok(Some(settings))
    }

    fn bind(
        &self,
        state: &mut EmbeddingState,
        registration: Option<Settings>,
    ) -> Result<Option<String>, GenericError> {
        let (row, data) = (&self.row, &self.data);
        // A direct model ID can collide with a startup mock or deployment-specific client.
        let mut settings = registration.unwrap_or_else(|| {
            let supplied =
                |name| text(&self.request.args, name).is_some_and(|value| !value.is_empty());
            Settings {
                verify: None,
                configured: Configured {
                    base: supplied("api_base"),
                    key: supplied("api_key"),
                },
                mock: None,
                credentials: Credentials::default(),
                defaults: EmbeddingDefaults::default(),
                row: RowSource::default(),
            }
        });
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
        let selected = Selected(state.clone(), Arc::clone(&self.server), settings);
        state.calls = match conflicts {
            None | Some((false, false)) => Arc::new(selected),
            Some(other) => Arc::new(Bedrock(selected, other)),
        };
        Ok(input_type)
    }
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
