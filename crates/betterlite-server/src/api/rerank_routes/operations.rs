use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_streams::duration::DURATION_KEY;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::BaseRerankConfig;
use betterlite_provider::api::rerank_operations::choice::{
    FamilyChoice, family_choice, map_with, optional_params, refusal, watsonx,
};
use betterlite_provider::api::rerank_operations::send::send_via;
use betterlite_provider::embedding_rerank_providers::rerank::FamilyRerankConfig;
use betterlite_provider::embedding_rerank_providers::rerank::environment_key::send_key;
use betterlite_provider::nvidia_nim_rerank::{NvidiaNimRerankSelection, select_rerank_config};
use betterlite_provider::vertex_media_dispatch::rerank::Ranking;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::SecretString;
use serde_json::Number;
use uuid::Uuid;

use crate::state::ServerState;

use self::dashscope::{map_dashscope, send_dashscope};
use self::hosted::{HostedVllmConfig, map_hosted};
use self::hosted_family::{map_hosted_family, send_hosted};

mod dashscope;
pub(super) mod hosted;
mod hosted_family;
mod together;

// B1013's provider mappings, the way the Python package's Operations answers them
pub(crate) struct RerankContext<'call> {
    pub(crate) environment: &'call BTreeMap<String, String>,
    pub(crate) cohere: &'call cohere_rerank_settings::Settings,
    pub(crate) host: &'call jina_infinity_rerank::Settings,
    pub(crate) server: &'call ServerState,
    pub(crate) redactor: &'call Redactor,
    pub(crate) vertex_mint: &'call CredentialCache,
    pub(crate) clock: &'call dyn WrapperClock,
}

pub(crate) struct ProxyOperations<'call> {
    context: RerankContext<'call>,
    client: ProxiedClient,
}

impl<'call> ProxyOperations<'call> {
    pub(crate) fn new(context: RerankContext<'call>) -> Self {
        Self {
            client: context.server.shared.client.clone(),
            context,
        }
    }

    const fn family(
        &self,
        kind: RerankConfig,
        key: Option<SecretString>,
    ) -> FamilyRerankConfig<'_> {
        FamilyRerankConfig {
            config: kind,
            cohere: self.context.cohere,
            host: self.context.host,
            environment_key: key,
        }
    }

    const fn hosted(&self) -> HostedVllmConfig<'_> {
        HostedVllmConfig {
            environment: self.context.environment,
        }
    }

    fn vertex_ranking<'rank>(
        &'rank self,
        params: VertexParams<'rank>,
    ) -> Ranking<'rank, ProxiedClient> {
        let sections = &self.context.server.config.sections;
        Ranking {
            settings: &sections.vertex_credential_sources,
            params,
            mint: self.context.vertex_mint,
            transport: &self.client,
            timeout: Duration::try_from_secs_f64(sections.routing_timeouts.global.seconds)
                .unwrap_or(Duration::from_mins(100)),
            new_id: Uuid::new_v4,
        }
    }

    async fn send_vertex(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        let project = param_text(request.litellm_params, "vertex_project");
        let ai_project = param_text(request.litellm_params, "vertex_ai_project");
        let location = param_text(request.litellm_params, "vertex_location");
        let ai_location = param_text(request.litellm_params, "vertex_ai_location");
        let credentials = configured(param_text(request.litellm_params, "vertex_credentials"));
        let ai_credentials =
            configured(param_text(request.litellm_params, "vertex_ai_credentials"));
        let params = VertexParams {
            project: project.as_deref(),
            ai_project: ai_project.as_deref(),
            location: location.as_deref(),
            ai_location: ai_location.as_deref(),
            credentials: credentials.as_ref(),
            ai_credentials: ai_credentials.as_ref(),
        };
        let entered = self.context.clock.monotonic();
        let answered = self.vertex_ranking(params).send(request, logging).await;
        timed(logging, self.context.clock, entered);
        answered
    }

    async fn send_family(
        &self,
        kind: RerankConfig,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        let secrets = &self.context.server.shared.live_secrets;
        // validate_environment reads its own names only when the dispatcher handed it no key
        let key = send_key(kind, &request, secrets).await?;
        let config = self.family(kind, key);
        self.send_selected(&config, request, logging).await
    }

    async fn send_selected<Config>(
        &self,
        config: &Config,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>>
    where
        Config: BaseRerankConfig,
    {
        let entered = self.context.clock.monotonic();
        let client = &self.client;
        let answered = send_via(config, request, logging, client, self.context.redactor).await;
        timed(logging, self.context.clock, entered);
        answered
    }
}

// track_llm_api_timing times the HTTP post alone, so the credential lookup and the mapping before it stay overhead
fn timed(logging: &mut LoggingState, clock: &dyn WrapperClock, entered: Duration) {
    let took = clock.monotonic().saturating_sub(entered);
    let took_ms = Number::from_f64(took.as_secs_f64().mul_add(1000.0_f64, 0.0_f64));
    let duration = took_ms.map_or(Json::Null, Json::Number);
    let details = &mut logging.model_call_details;
    details.insert(DURATION_KEY.to_owned(), duration);
}

impl RerankOperations for ProxyOperations<'_> {
    fn map_options(&self, request: OptionsRequest<'_>) -> Result<Params, Box<RawException>> {
        if request.config == SelectedConfig::VertexAi {
            return self
                .vertex_ranking(VertexParams::default())
                .map_options(request);
        }
        let (params, config, model, provider) = optional_params(request);
        // LiteLLM maps Together's logging options with Cohere's config before calling its dedicated handler.
        if provider == "together_ai" {
            return map_with(
                &self.family(RerankConfig::Cohere, None),
                params,
                model,
                provider,
            );
        }
        if config == SelectedConfig::Watsonx {
            return watsonx::map_options(self.client.clone(), params, model, provider);
        }
        match family_choice(config, provider) {
            FamilyChoice::Family(kind) => {
                map_with(&self.family(kind, None), params, model, provider)
            }
            FamilyChoice::Dashscope(brand) => map_dashscope(brand, params, model, provider),
            FamilyChoice::Hosted(family) => map_hosted_family(family, params, model, provider),
            FamilyChoice::HostedVllm => map_hosted(&self.hosted(), params, model, provider),
            FamilyChoice::Nvidia => match select_rerank_config(model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    map_with(&selected, params, model, provider)
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    map_with(&selected, params, model, provider)
                }
            },
            FamilyChoice::Refused(kind) => Err(Box::new(refusal(model, provider, kind))),
        }
    }

    async fn send(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        let (provider, model) = (request.provider, request.model);
        if provider == "together_ai" {
            let entered = self.context.clock.monotonic();
            let answered = together::send(&self.client, &request).await;
            timed(logging, self.context.clock, entered);
            return answered.map_err(|error| error.exception(&request));
        }
        if request.config == SelectedConfig::VertexAi {
            return self.send_vertex(request, logging).await;
        }
        if request.config == SelectedConfig::Watsonx {
            let entered = self.context.clock.monotonic();
            let sent = watsonx::send(
                &self.context.server.shared.live_secrets,
                &self.client,
                self.context.redactor,
                request,
                logging,
            )
            .await;
            timed(logging, self.context.clock, entered);
            return sent;
        }
        match family_choice(request.config, provider) {
            FamilyChoice::Family(kind) => self.send_family(kind, request, logging).await,
            FamilyChoice::Dashscope(brand) => send_dashscope(self, brand, request, logging).await,
            FamilyChoice::Hosted(family) => send_hosted(self, family, request, logging).await,
            FamilyChoice::HostedVllm => self.send_selected(&self.hosted(), request, logging).await,
            FamilyChoice::Nvidia => match select_rerank_config(model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    self.send_selected(&selected, request, logging).await
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    self.send_selected(&selected, request, logging).await
                }
            },
            FamilyChoice::Refused(kind) => Err(Box::new(refusal(model, provider, kind))),
        }
    }
}

fn param_text(params: &BTreeMap<String, Json>, name: &str) -> Option<String> {
    match params.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn configured(text: Option<String>) -> Option<ConfiguredCredentials> {
    let value = text?;
    match ConfiguredCredentials::from_text(value.clone()) {
        Ok(credentials) => Some(credentials),
        Err(_error) => Some(ConfiguredCredentials::Text(SecretString::from(value))),
    }
}

mod tests;
