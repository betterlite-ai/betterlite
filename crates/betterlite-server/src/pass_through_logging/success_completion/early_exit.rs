use std::sync::Arc;

use betterlite_core::relay::assemblyai::{
    AssemblyAiLogging, AssemblyCredentialSource, AssemblyLogCall, AssemblySleeper,
    AssemblyTranscriptLogSink, AssemblyTranscriptTransport,
};
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::Method;

use crate::pass_through_logging::tinyfish::billing::{
    AsyncRun, TinyfishRunBilling as TinyfishBilling,
};
use crate::pass_through_logging::tinyfish::{is_tinyfish_async_route, should_log_tinyfish_request};
use crate::pass_through_logging::transcribe_logging::{ScheduleInput, TranscribeLogger};
use crate::passthrough::PassthroughLogPayload;

use super::exchange::UpstreamExchange;

pub const STANDARD_PAYLOAD_KEY: &str = "standard_pass_through_logging_payload";

// start_async_run_billing's arguments: no end_time and no request_body, as LiteLLM calls it.
pub struct TinyfishRunStart<'call> {
    pub response_body: Option<&'call Json>,
    pub logging_obj: Arc<StreamLoggingObject>,
    pub result: &'call str,
    pub start_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub kwargs: &'call PassThroughLoggingKwargs,
}

pub struct AssemblyAiCall<'call> {
    pub exchange: &'call UpstreamExchange,
    pub response_body: Json,
    pub logging_obj: Arc<StreamLoggingObject>,
    pub url_route: &'call str,
    pub result: &'call str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub kwargs: &'call PassThroughLoggingKwargs,
}

pub struct TranscribeScheduleCall<'call> {
    pub exchange: &'call UpstreamExchange,
    pub response_body: Option<&'call JsonMap>,
    pub logging_obj: Arc<StreamLoggingObject>,
    pub url_route: &'call str,
    pub result: &'call str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub request_body: &'call JsonMap,
    pub log: Arc<dyn StreamSuccessDispatch>,
    pub kwargs: &'call PassThroughLoggingKwargs,
    pub payload: &'call PassthroughLogPayload,
}

pub trait TinyfishRunBilling: Send + Sync {
    fn should_log_request(&self, method: &Method, url_route: &str) -> bool;
    fn is_run_async_route(&self, url_route: &str) -> bool;
    fn start_async_run_billing(&self, call: TinyfishRunStart<'_>);
}

pub trait AssemblyAiRelayLogging: Send + Sync {
    fn should_log_request(&self, method: &Method) -> bool;
    fn log(&self, call: AssemblyAiCall<'_>);
}

pub trait TranscribeJobScheduler: Send + Sync {
    fn schedule(&self, call: TranscribeScheduleCall<'_>);
}

pub struct EarlyExitHandlers {
    pub tinyfish: Arc<dyn TinyfishRunBilling>,
    pub assemblyai: Arc<dyn AssemblyAiRelayLogging>,
    pub transcribe: Arc<dyn TranscribeJobScheduler>,
}

impl EarlyExitHandlers {
    #[must_use]
    pub fn production<Credentials, Transport, Pricing, Sleeper, Sink>(
        tinyfish: Arc<TinyfishBilling>,
        assemblyai: Arc<AssemblyAiLogging<Credentials, Transport, Pricing, Sleeper, Sink>>,
        transcribe: Arc<TranscribeLogger>,
        payload_builder: Arc<dyn StandardPayloadBuilder>,
    ) -> Self
    where
        Credentials: AssemblyCredentialSource + Send + Sync + 'static,
        Transport: AssemblyTranscriptTransport + Send + Sync + 'static,
        Pricing: PriceLookup + Send + Sync + 'static,
        Sleeper: AssemblySleeper + Send + Sync + 'static,
        Sink: AssemblyTranscriptLogSink + Send + Sync + 'static,
    {
        Self {
            tinyfish: Arc::new(TinyfishBillingAdapter { billing: tinyfish }),
            assemblyai: Arc::new(AssemblyAiAdapter {
                logging: assemblyai,
            }),
            transcribe: Arc::new(TranscribeAdapter {
                logger: transcribe,
                payload_builder,
            }),
        }
    }
}

struct TinyfishBillingAdapter {
    billing: Arc<TinyfishBilling>,
}

impl TinyfishRunBilling for TinyfishBillingAdapter {
    // forwards B3648's predicate; tests stub the trait and never build the billing service
    #[cfg_attr(test, mutants::skip)]
    fn should_log_request(&self, method: &Method, url_route: &str) -> bool {
        should_log_tinyfish_request(method.as_str(), url_route)
    }

    // forwards B3648's route check; path_tinyfish_get_on_an_async_route_still_skips carries the rule through the fake
    #[cfg_attr(test, mutants::skip)]
    fn is_run_async_route(&self, url_route: &str) -> bool {
        is_tinyfish_async_route(url_route)
    }

    // B3649's service needs credentials, transport and a clock that no test builds; async_run is tested instead
    #[cfg_attr(test, mutants::skip)]
    fn start_async_run_billing(&self, call: TinyfishRunStart<'_>) {
        drop(self.billing.start_async_run_billing(async_run(&call)));
    }
}

// B3649's AsyncRun, whose poller posts through the logging object's own dispatcher.
#[must_use]
pub fn async_run<'call>(call: &TinyfishRunStart<'call>) -> AsyncRun<'call> {
    AsyncRun {
        logging_obj: Arc::clone(&call.logging_obj),
        response_body: call.response_body,
        result: call.result.to_owned(),
        kwargs: call.kwargs.clone(),
        log: Arc::clone(&call.logging_obj.dispatch),
        start_time: call.start_time,
    }
}

pub struct AssemblyAiAdapter<Credentials, Transport, Pricing, Sleeper, Sink> {
    logging: Arc<AssemblyAiLogging<Credentials, Transport, Pricing, Sleeper, Sink>>,
}

impl<Credentials, Transport, Pricing, Sleeper, Sink> AssemblyAiRelayLogging
    for AssemblyAiAdapter<Credentials, Transport, Pricing, Sleeper, Sink>
where
    Credentials: AssemblyCredentialSource + Send + Sync + 'static,
    Transport: AssemblyTranscriptTransport + Send + Sync + 'static,
    Pricing: PriceLookup + Send + Sync + 'static,
    Sleeper: AssemblySleeper + Send + Sync + 'static,
    Sink: AssemblyTranscriptLogSink + Send + Sync + 'static,
{
    // POST only, the same rule B3647's log applies; no test builds the five ports behind this adapter
    #[cfg_attr(test, mutants::skip)]
    fn should_log_request(&self, method: &Method) -> bool {
        *method == Method::POST
    }

    // forwards to B3647's spawn; adapter_assemblyai_builds_the_leaf_call tests the call it hands over
    #[cfg_attr(test, mutants::skip)]
    fn log(&self, call: AssemblyAiCall<'_>) {
        self.logging.log(assembly_log_call(call));
    }
}

// B3647's AssemblyLogCall: the request method as text, the owned body and the kwargs.
#[must_use]
pub fn assembly_log_call(call: AssemblyAiCall<'_>) -> AssemblyLogCall {
    AssemblyLogCall {
        request_method: call.exchange.request_method.as_str().to_owned(),
        response_body: call.response_body,
        url_route: Some(call.url_route.to_owned()),
        result: call.result.to_owned(),
        start_time: call.start_time,
        end_time: call.end_time,
        cache_hit: call.cache_hit,
        kwargs: call.kwargs.clone(),
    }
}

struct TranscribeAdapter {
    logger: Arc<TranscribeLogger>,
    payload_builder: Arc<dyn StandardPayloadBuilder>,
}

impl TranscribeJobScheduler for TranscribeAdapter {
    // B3646's logger needs a rate table and task tracker no test builds; transcribe_schedule is tested instead
    #[cfg_attr(test, mutants::skip)]
    fn schedule(&self, call: TranscribeScheduleCall<'_>) {
        let input = transcribe_schedule(call, Arc::clone(&self.payload_builder));
        drop(self.logger.schedule_priced_job_logging(input));
    }
}

// B3646's ScheduleInput, with LiteLLM's standard_pass_through_logging_payload riding in the kwargs.
#[must_use]
pub fn transcribe_schedule(
    call: TranscribeScheduleCall<'_>,
    payload_builder: Arc<dyn StandardPayloadBuilder>,
) -> ScheduleInput<'_> {
    let mut kwargs = call.kwargs.clone();
    kwargs
        .entries
        .insert(STANDARD_PAYLOAD_KEY.to_owned(), call.payload.to_json());
    ScheduleInput {
        request_headers: &call.exchange.request_headers,
        request_url: &call.exchange.request_url,
        response_body: call.response_body,
        logging_obj: call.logging_obj,
        url_route: call.url_route,
        result: call.result,
        start_time: call.start_time,
        end_time: call.end_time,
        cache_hit: call.cache_hit,
        request_body: call.request_body,
        log: call.log,
        kwargs,
        payload_builder,
    }
}
