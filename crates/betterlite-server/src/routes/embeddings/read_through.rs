use crate::api::request_intake::IntakeCaller;
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::{
    Section as _, azure_credentials, bedrock_settings, router_weights::Group,
};
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_catalog::scope::{all_deployments, litellm_model};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::fields::text as parameter;
use betterlite_router::router_core::candidates::weights;
use betterlite_router::simple_shuffle::{Candidate, scoped::select};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use axum::response::Response;
use betterlite_core::operation::embedding::EmbeddingRoute;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::provider_error::ProviderFailure;

use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights;

use super::vertex::{Selected, Settings};
use super::{EmbeddingState, Hooked, render};

pub(super) struct NotFound {
    pub(super) message: String,
    source: Option<RowError>,
}

pub(super) async fn route(
    state: &mut EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    hooked: Option<&Hooked>,
) -> Result<ChatDeployment, NotFound> {
    let model_text = model.map(str::to_owned);
    let scope = router_weights::scope(caller, model).await;
    let executor = Arc::clone(&state.executor);
    let host = caller.server.as_ref();
    let target = host.zip(hooked).map(|pair| Target::new(pair, model));
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        let scoped = Arc::clone(&scope);
        let current = target.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
            let legacy = || Some(Ok((scoped.pick(&shared_executor).ok()?.clone(), None)));
            let picked = current.map_or_else(legacy, |targeting| targeting.pick(&legacy));
            picked.ok_or_else(|| ProxyModelNotFoundError::new(endpoint, text, true))
        }
    };
    let read_through = state.read_through.as_deref();
    match route_with_read_through(model, read_through, attempt).await {
        Ok(Ok((row, options))) => {
            if let Some((server, settings)) = host.zip(options) {
                state.calls = Arc::new(Selected(state.clone(), Arc::clone(server), settings));
            }
            Ok(row)
        }
        Ok(Err(cause)) => Err(NotFound {
            message: String::new(),
            source: Some(cause),
        }),
        Err(error) => Err(NotFound {
            source: None,
            message: state
                .executor
                .redactor
                .redact_internal_details(&error.detail.error),
        }),
    }
}

pub(super) fn not_found_response(not_found: NotFound, call_id: &str) -> Response {
    if not_found.source.is_some() {
        let reason = String::from("the embedding deployment could not be decoded");
        return render(EmbeddingRoute::internal(reason), call_id, None, None);
    }
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: not_found.message.clone(),
        upstream_headers: None,
    };
    render(route, call_id, None, Some(not_found.message))
}

type Pick = Result<(ChatDeployment, Option<Settings>), RowError>;
struct Target {
    server: Arc<ServerState>,
    group: String,
    team: Option<String>,
    scoped: Group,
}
impl Target {
    fn new(pair: (&Arc<ServerState>, &Hooked), model: Option<&str>) -> Arc<Self> {
        let (server, step) = pair;
        let name = model.unwrap_or("None");
        let aliases = &server.config.sections.deployment_catalog.model_group_alias;
        let group = aliases
            .get(name)
            .filter(|alias| !alias.model.is_empty())
            .map_or(name, |alias| alias.model.as_str());
        // Intake strips client weights, then the pre-call step installs the key or team's validated weights.
        let scoped = step
            .data
            .get("_router_weights")
            .and_then(|groups| groups.get(group))
            .and_then(|settings| serde_json::from_value(settings.clone()).ok())
            .unwrap_or_default();
        Arc::new(Self {
            server: Arc::clone(server),
            group: group.to_owned(),
            team: team_id(&step.hooks.key).map(str::to_owned),
            scoped,
        })
    }

    fn pick(&self, legacy: &dyn Fn() -> Option<Pick>) -> Option<Pick> {
        let chat = &self.server.executor;
        let catalog = &chat.model_cost.load().catalog;
        let listed = chat.deployments.iter().enumerate();
        let mut matches = listed.filter(|(_, row)| row.model_group == self.group);
        let startup = matches
            .clone()
            .any(|(_, row)| Adapter::select(row, catalog).is_some());
        if let Some(router) = self.server.shared.router.get() {
            let view = router.catalog_snapshot();
            let rows = all_deployments(&view, &self.group, self.team.as_deref());
            let adapter = |row: &DeploymentSpec| {
                let name = litellm_model(row);
                let custom = parameter(&row.litellm_params, "custom_llm_provider");
                let full = custom.map(|provider| format!("{provider}/{name}"));
                Adapter::named(full.as_deref().unwrap_or(name), catalog).is_some()
            };
            if startup || rows.iter().any(adapter) {
                return self.installed(&rows);
            }
            return legacy();
        }
        if !startup {
            return legacy();
        }
        let mut candidates = Vec::new();
        for (_, row) in matches.clone() {
            let ChatDeployment {
                weight, rpm, tpm, ..
            } = *row;
            let metrics = Candidate { weight, rpm, tpm };
            candidates.push((row.model_id.as_str(), metrics));
        }
        let (index, row) = matches.nth(self.draw(&candidates)?)?;
        Some(Ok((row.clone(), Some(self.settings(index)?))))
    }

    fn settings(&self, index: usize) -> Option<Settings> {
        let config = &self.server.config;
        let sections = &config.sections;
        let azure = sections.azure_credentials.deployments.get(index)?;
        Some(Settings {
            verify: config.model_list.get(index)?.litellm_params.ssl_verify,
            mock: sections.mock_response.deployments.get(index)?.clone(),
            aws: sections.bedrock_settings.deployments.get(index)?.clone(),
            token: azure.azure_ad_token.clone(),
        })
    }

    fn installed(&self, rows: &[DeploymentSpec]) -> Option<Pick> {
        let metrics = weights(rows)
            .inspect_err(|error| tracing::warn!(%error,"invalid deployment weight"))
            .ok()?;
        let pool: Vec<_> = rows
            .iter()
            .zip(metrics)
            .map(|(row, metric)| (row.id().unwrap_or_default(), metric))
            .collect();
        let spec = rows.get(self.draw(&pool)?)?;
        Some(resolve(&self.server, spec).map(|(row, settings)| (row, Some(settings))))
    }

    fn draw(&self, pool: &[(&str, Candidate)]) -> Option<usize> {
        let rng = &self.server.executor.random;
        let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
        select(pool, &self.scoped, &mut *random).ok()
    }
}

fn field<T>(params: &JsonObject, key: &str) -> Result<Option<T>, serde_json::Error>
where
    T: DeserializeOwned,
{
    let bytes = serde_json::to_vec(&params.get(key))?;
    serde_json::from_slice(&bytes)
}

pub(super) fn resolve(
    server: &ServerState,
    spec: &DeploymentSpec,
) -> Result<(ChatDeployment, Settings), RowError> {
    let params = &spec.litellm_params;
    let entry = ModelDeployment {
        model_name: spec.model_name.clone(),
        model_info: ModelInfo {
            id: spec.id().map(str::to_owned),
            access_groups: Vec::new(),
        },
        litellm_params: parameters(params)?,
    };
    let azure_api = Arc::clone(&server.azure_runtime.composition);
    let costs = Arc::clone(&server.executor.model_cost);
    let mut env = server.shared.environment.clone();
    // RowInputs inherits ConfigLoader's normalized policy through OpenAiDefaults.
    env.remove("LITELLM_DROP_PARAMS");
    let inputs = RowInputs::new(&server.config, env, costs, azure_api);
    let deployment = inputs.resolve(&entry, params)?;
    let document = serde_json::to_vec(&BTreeMap::from([("model_list", [spec.to_json()])]))?;
    let mut aws =
        serde_json::from_slice::<bedrock_settings::Raw>(&document)?.convert(&inputs.environment)?;
    let mut azure = serde_json::from_slice::<azure_credentials::Raw>(&document)?
        .convert(&inputs.environment)?;
    let settings = Settings {
        verify: entry.litellm_params.ssl_verify,
        mock: field(params, "mock_response")?,
        aws: aws.deployments.pop().unwrap_or_default(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
    };
    Ok((deployment, settings))
}

fn parameters(params: &JsonObject) -> Result<LiteLlmParams, serde_json::Error> {
    Ok(LiteLlmParams {
        model: field(params, "model")?,
        api_key: field(params, "api_key")?,
        api_base: field(params, "api_base")?,
        api_version: field(params, "api_version")?,
        ssl_verify: field(params, "ssl_verify")?,
        timeout: field(params, "timeout")?,
        stream_timeout: field(params, "stream_timeout")?,
        max_retries: field(params, "max_retries")?,
        weight: field(params, "weight")?,
        rpm: field(params, "rpm")?,
        tpm: field(params, "tpm")?,
    })
}
