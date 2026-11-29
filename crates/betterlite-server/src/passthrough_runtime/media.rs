use super::RuntimeInputs;
use super::rates::CatalogSpeechRates;
use crate::cost_service::CostService;
// ast-grep-ignore: no-long-names - B3606's Deepgram handler name
use crate::media_relay_logging::deepgram::deepgram_listen_passthrough_handler;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_logging::background_tasks::BackgroundTasks;
use crate::pass_through_logging::provider_dispatch::branch::ProviderBranch;
use crate::pass_through_logging::provider_dispatch::deepgram::DeepgramListenLogger;
use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::handler::ProviderLogOutcome;
use crate::pass_through_logging::tinyfish::TINYFISH_PROVIDER;
use crate::pass_through_logging::tinyfish::billing::{
    BillingDeps, ProductionPayload, TinyfishRunBilling,
};
use crate::pass_through_logging::tinyfish::fetch::{
    RunCredentials, RunFetchFuture, RunReply, RunRequest, RunTransport,
};
use crate::pass_through_logging::tinyfish::poll::{MonotonicClock, TokioSleeper};
use crate::pass_through_logging::transcribe_logging::{
    JobPricingFuture, JobPricingRequest, LivePricing, TranscribeLogger,
};
use async_trait::async_trait;
use betterlite_bedrock::aws_endpoints::sts::StsClientKwargs;
use betterlite_bedrock::credentials::AwsCredentialResolver;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_core::api::media_relay_logging::deepgram::DeepgramListenRequest;
use betterlite_core::cost::completion::args::{
    CostCalculator, SpecialBorrows, SyncImage, ToolBorrows,
};
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::tool_fees::prices::ToolPrices;
use betterlite_provider::pricing::grounding::{GroundingPricing, ProviderFormulas};
use betterlite_provider::pricing::image::ProviderImagePricing;
use betterlite_transcribe::live::{LiveDeps, price_transcription_job_live};
use http::Method;
use rust_decimal::Decimal;
use secrecy::SecretString;
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::sync::Semaphore;
use url::Url;

// B3645's live-pricing bundle over the supplied credential chain, HTTP client and STS settings.
pub struct AwsLivePricing {
    chain: Arc<AwsCredentialChain>,
    sts: Arc<StsClientKwargs>,
    http: ProxiedClient,
}
impl LivePricing for AwsLivePricing {
    fn price<'call>(
        &'call self,
        request: JobPricingRequest<'call>,
        download_slots: Arc<Semaphore>,
    ) -> JobPricingFuture<'call> {
        let chain = Arc::clone(&self.chain);
        let sts = Arc::clone(&self.sts);
        let http = self.http.clone();
        let job_name = request.job_name.to_owned();
        let region = request.aws_region_name.to_owned();
        let cost_per_second = request.cost_per_second;
        let started_job = request.started_job.clone();
        Box::pin(async move {
            let resolver = AwsCredentialResolver {
                cache: chain.cache.as_ref(),
                native: chain.native.as_ref(),
                secrets: chain.secrets.as_ref(),
                sts: sts.as_ref(),
                max_policy_size: chain.max_policy_size,
            };
            let deps = LiveDeps {
                resolver: &resolver,
                http,
                region,
                download_slots,
            };
            price_transcription_job_live(&job_name, cost_per_second, started_job, deps).await
        })
    }
}

// LiteLLM reads the Agent API key from the pass-through credential router on every poll.
pub struct TinyfishCredentials {
    router: Arc<PassthroughEndpointRouter>,
}
impl RunCredentials for TinyfishCredentials {
    fn api_key(&self) -> Option<SecretString> {
        self.router.get_credentials(TINYFISH_PROVIDER, None)
    }
}

// The poll GET through the proxy's one outbound client, with the poll's own 30-second deadline.
pub struct TinyfishTransport {
    http: ProxiedClient,
}
impl RunTransport for TinyfishTransport {
    fn get(&self, request: RunRequest) -> RunFetchFuture<'_> {
        Box::pin(async move {
            let url = Url::parse(&request.url)
                .map_err(|source| TransportError::RedirectUrl { source })?;
            let reply = self
                .http
                .send_buffered(OutboundRequest {
                    method: Method::GET,
                    url,
                    query: Vec::new(),
                    headers: request.headers,
                    body: RequestBody::Empty,
                    deadline: request.timeout,
                })
                .await?;
            Ok(RunReply {
                status: reply.status,
                body: reply.body,
            })
        })
    }
}

// B3606's Deepgram listen leaf over the same cost service every other provider prices with.
pub struct DeepgramBilling {
    pub service: Arc<CostService<ProviderFormulas>>,
    pub counter: Arc<dyn BillingTokenCounter>,
}
impl DeepgramBilling {
    // The one-call calculator over CostService's own collaborators, the same shape its own charges build.
    fn calculator<'call>(
        &'call self,
        image: &'call SyncImage<'call, ProviderImagePricing<'call>>,
        tools: &'call GroundingPricing<'call, ProviderFormulas>,
        resolution: &'call ResolutionContext<'call>,
    ) -> CostCalculator<
        'call,
        CatalogLookup,
        SyncImage<'call, ProviderImagePricing<'call>>,
        CatalogLookup,
    > {
        CostCalculator {
            special: SpecialBorrows {
                lookup: &self.service.lookup,
                resolver: &self.service.lookup,
                image_policy: image,
                special_policy: &*self.service.policies.special,
                size_pattern: &self.service.pattern,
                database: &self.service.database,
                replicate_models: &self.service.models,
                replicate_price: Decimal::from_parts(14, 0, 0, false, 4),
                discount: &self.service.discount,
                margin: &self.service.margin,
            },
            catalog: &self.service.lookup,
            inference: &self.service.lookup,
            counter: self.counter.as_ref(),
            price_policy: &*self.service.policies.price,
            resolution,
            tools: ToolBorrows {
                source: &self.service.lookup,
                policy: tools,
                prices: &ToolPrices::PINNED,
            },
        }
    }
}
#[async_trait]
impl DeepgramListenLogger for DeepgramBilling {
    async fn listen_outcome(
        &self,
        logging_obj: &StreamLoggingObject,
        request: &DeepgramListenRequest<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let mut clock = SystemTime::now;
        let moment = reading(&mut clock)
            .map_err(|error| ProviderLogError::handler(ProviderBranch::DeepgramListen, error))?;
        let resolution = self.service.lookup.resolution();
        let image = SyncImage {
            build: |lookup, database, moment| ProviderImagePricing {
                lookup,
                database,
                moment,
            },
            lookup: &self.service.lookup,
            database: &self.service.database,
            moment,
        };
        let tools = GroundingPricing {
            formulas: self.service.policies.formulas,
            model_key: None,
        };
        let calculator = self.calculator(&image, &tools, &resolution);
        let outcome =
            // ast-grep-ignore: no-long-names - B3606's Deepgram handler name
            deepgram_listen_passthrough_handler(logging_obj, request, &calculator, &mut clock)
                .await
                .map_err(|error| {
                    ProviderLogError::handler(ProviderBranch::DeepgramListen, error)
                })?;
        Ok(ProviderLogOutcome::from(outcome))
    }
}

// B3649's Agent billing service over the runtime's credential router, HTTP client, clock and task tracker.
pub(super) fn tinyfish_billing(inputs: &RuntimeInputs) -> TinyfishRunBilling {
    TinyfishRunBilling::new(
        inputs.tinyfish.clone(),
        BillingDeps {
            credentials: Arc::new(TinyfishCredentials {
                router: Arc::clone(&inputs.credentials),
            }),
            transport: Arc::new(TinyfishTransport {
                http: inputs.http.clone(),
            }),
            monotonic: Arc::new(MonotonicClock {
                origin: Instant::now(),
            }),
            sleeper: Arc::new(TokioSleeper),
            clock: Arc::clone(&inputs.clock),
            payload: Arc::new(ProductionPayload),
            tasks: BackgroundTasks {
                tasks: inputs.tasks.clone(),
            },
        },
    )
}

// B3646's Transcribe logger over B3645's live pricer and the catalog's per-second rate.
pub(super) fn transcribe_logger(
    inputs: &RuntimeInputs,
    rates: Arc<CatalogSpeechRates>,
) -> Arc<TranscribeLogger> {
    let pricing = AwsLivePricing {
        chain: Arc::clone(&inputs.aws),
        sts: Arc::clone(&inputs.aws_sts),
        http: inputs.http.clone(),
    };
    Arc::new(TranscribeLogger::production(
        pricing,
        rates,
        inputs.tasks.clone(),
    ))
}
