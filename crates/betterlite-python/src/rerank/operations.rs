use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest,
};
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_operations::choice::{
    FamilyChoice, FamilyRefusal, family_choice, map_with, optional_params, refusal,
};
use betterlite_provider::api::rerank_operations::send::send_via;
use betterlite_provider::embedding_rerank_providers::rerank::FamilyRerankConfig;
use betterlite_provider::embedding_rerank_providers::rerank::environment_key::send_key;
use betterlite_provider::nvidia_nim_rerank::{NvidiaNimRerankSelection, select_rerank_config};
use secrecy::SecretString;

use super::session::RerankSession;

pub(crate) struct Operations<'call> {
    session: &'call RerankSession,
    cohere: &'call cohere_rerank_settings::Settings,
    host: &'call jina_infinity_rerank::Settings,
    provider: Mutex<Option<String>>,
    provider_ms: AtomicU64,
}

impl<'call> Operations<'call> {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) const fn new(
        session: &'call RerankSession,
        cohere: &'call cohere_rerank_settings::Settings,
        host: &'call jina_infinity_rerank::Settings,
    ) -> Self {
        Self {
            session,
            cohere,
            host,
            provider: Mutex::new(None),
            provider_ms: AtomicU64::new(0),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn provider(&self) -> Option<String> {
        self.provider
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // arerank reports the response time its own transport did not spend as the wrapper's overhead
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn overhead_ms(&self, response_ms: f64) -> f64 {
        f64::from_bits(self.provider_ms.load(Ordering::Relaxed))
            .mul_add(-1.0_f64, response_ms)
            .max(0.0_f64)
    }

    #[cfg_attr(test, mutants::skip)]
    fn family(
        &self,
        family_kind: RerankConfig,
        key: Option<SecretString>,
    ) -> FamilyRerankConfig<'_> {
        FamilyRerankConfig {
            config: family_kind,
            cohere: self.cohere,
            host: self.host,
            environment_key: key,
        }
    }

    // validate_environment reads its own names only when the dispatcher handed it no key
    #[cfg_attr(test, mutants::skip)]
    async fn send_family(
        &self,
        family_kind: RerankConfig,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        let key = send_key(family_kind, &request, &self.session.secrets).await?;
        let config = self.family(family_kind, key);
        let client = &self.session.client;
        send_via(&config, request, logging, client, &self.session.redactor).await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn send_config(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        let started = Instant::now();
        let client = &self.session.client;
        let redactor = &self.session.redactor;
        let outcome = match family_choice(request.config, request.provider) {
            FamilyChoice::Family(kind) => self.send_family(kind, request, logging).await,
            // the Python package's rerank surface has no hosted_vllm, DashScope family or hosted provider config of its own
            FamilyChoice::HostedVllm
            | FamilyChoice::Dashscope(_)
            | FamilyChoice::AzureAi
            | FamilyChoice::HuggingFace
            | FamilyChoice::FireworksAi => Err(Box::new(refusal(
                request.model,
                request.provider,
                FamilyRefusal::NotWired,
            ))),
            FamilyChoice::Nvidia => match select_rerank_config(request.model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    send_via(&selected, request, logging, client, redactor).await
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    send_via(&selected, request, logging, client, redactor).await
                }
            },
            FamilyChoice::Refused(refusal_kind) => Err(Box::new(refusal(
                request.model,
                request.provider,
                refusal_kind,
            ))),
        };
        let provider_ms = started.elapsed().as_secs_f64().mul_add(1000.0_f64, 0.0_f64);
        self.provider_ms
            .store(provider_ms.to_bits(), Ordering::Relaxed);
        outcome
    }
}

impl RerankOperations for Operations<'_> {
    #[cfg_attr(test, mutants::skip)]
    fn map_options(&self, request: OptionsRequest<'_>) -> Result<Params, Box<RawException>> {
        let (params, config, model, provider) = optional_params(request);
        *self.provider.lock().unwrap_or_else(PoisonError::into_inner) = Some(provider.to_owned());
        match family_choice(config, provider) {
            FamilyChoice::Family(kind) => {
                map_with(&self.family(kind, None), params, model, provider)
            }
            FamilyChoice::HostedVllm
            | FamilyChoice::Dashscope(_)
            | FamilyChoice::AzureAi
            | FamilyChoice::HuggingFace
            | FamilyChoice::FireworksAi => {
                Err(Box::new(refusal(model, provider, FamilyRefusal::NotWired)))
            }
            FamilyChoice::Nvidia => match select_rerank_config(model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    map_with(&selected, params, model, provider)
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    map_with(&selected, params, model, provider)
                }
            },
            FamilyChoice::Refused(refusal_kind) => {
                Err(Box::new(refusal(model, provider, refusal_kind)))
            }
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn send(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> impl Future<Output = Result<RerankResponse, Box<RawException>>> + Send {
        self.send_config(request, logging)
    }
}
