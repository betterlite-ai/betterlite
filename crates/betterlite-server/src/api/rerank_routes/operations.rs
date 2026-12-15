use std::collections::BTreeMap;
use std::future::Future;

use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_operations::choice::{
    FamilyChoice, family_choice, map_with, optional_params, refusal, watsonx,
};
use betterlite_provider::api::rerank_operations::send::send_via;
use betterlite_provider::embedding_rerank_providers::rerank::FamilyRerankConfig;
use betterlite_provider::nvidia_nim_rerank::{NvidiaNimRerankSelection, select_rerank_config};
use betterlite_redact::secret::Redactor;

use self::hosted::{HostedVllmConfig, map_hosted};

pub(super) mod hosted;

// B1013's provider mappings, the way the Python package's Operations answers them
pub(crate) struct ProxyOperations<'call> {
    environment: &'call BTreeMap<String, String>,
    cohere: &'call cohere_rerank_settings::Settings,
    host: &'call jina_infinity_rerank::Settings,
    client: ProxiedClient,
    redactor: &'call Redactor,
}

impl<'call> ProxyOperations<'call> {
    pub(crate) const fn new(
        environment: &'call BTreeMap<String, String>,
        cohere: &'call cohere_rerank_settings::Settings,
        host: &'call jina_infinity_rerank::Settings,
        client: ProxiedClient,
        redactor: &'call Redactor,
    ) -> Self {
        Self {
            environment,
            cohere,
            host,
            client,
            redactor,
        }
    }

    fn family(&self, kind: RerankConfig) -> FamilyRerankConfig<'_> {
        FamilyRerankConfig {
            config: kind,
            cohere: self.cohere,
            host: self.host,
            environment: self.environment,
        }
    }

    const fn hosted(&self) -> HostedVllmConfig<'_> {
        HostedVllmConfig {
            environment: self.environment,
        }
    }

    async fn send_config(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        if request.config == SelectedConfig::Watsonx {
            return watsonx::send(
                self.environment,
                &self.client,
                self.redactor,
                request,
                logging,
            )
            .await;
        }
        match family_choice(request.config, request.provider) {
            FamilyChoice::Family(kind) => {
                let config = self.family(kind);
                send_via(&config, request, logging, &self.client, self.redactor).await
            }
            FamilyChoice::HostedVllm => {
                let config = self.hosted();
                send_via(&config, request, logging, &self.client, self.redactor).await
            }
            FamilyChoice::Nvidia => match select_rerank_config(request.model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    send_via(&selected, request, logging, &self.client, self.redactor).await
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    send_via(&selected, request, logging, &self.client, self.redactor).await
                }
            },
            FamilyChoice::Refused(kind) => {
                Err(Box::new(refusal(request.model, request.provider, kind)))
            }
        }
    }
}

impl RerankOperations for ProxyOperations<'_> {
    fn map_options(&self, request: OptionsRequest<'_>) -> Result<Params, Box<RawException>> {
        let (params, config, model, provider) = optional_params(request);
        if config == SelectedConfig::Watsonx {
            return watsonx::map_options(
                self.environment,
                self.client.clone(),
                params,
                model,
                provider,
            );
        }
        match family_choice(config, provider) {
            FamilyChoice::Family(kind) => map_with(&self.family(kind), params, model, provider),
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

    fn send(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> impl Future<Output = Result<RerankResponse, Box<RawException>>> + Send {
        self.send_config(request, logging)
    }
}

#[path = "../audio_routes/production/rerank_operations/tests.rs"]
mod tests;
