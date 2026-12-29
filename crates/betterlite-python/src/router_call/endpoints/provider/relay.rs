pub(in crate::router_call::endpoints) mod projection;
use self::projection::handler;
use super::{
    Arc, BTreeMap, Executor, GenericError, Json, ProxiedClient, SystemTime, WrapperClock,
    async_trait,
    error::{internal, status},
    response_usage::BilledStream,
    text_stream::TextStream,
};
use crate::completion::ports::SystemIds;
use crate::router_call::assembly::Assembled;
use crate::router_call::endpoints::destination::guard;
use betterlite_bedrock::{
    credentials::chain::AwsCredentialChain, passthrough::sdk_call::BedrockSdkCall,
};
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::passthrough_call::{PassthroughRelay, ports::PassthroughPorts};
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource, PrefetchedSource, SourceFailure,
};
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::decisions::HiddenParams;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_passthrough::{
    ALLM_PASSTHROUGH_ROUTE, PassthroughRuntime, passthrough_executors,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use std::{cell::Cell, vec::IntoIter};
pub(super) fn routes(
    client: &ProxiedClient,
    clock: Arc<dyn WrapperClock>,
    env: BTreeMap<String, String>,
    success: Option<Arc<OwnedSuccessHandler>>,
) -> Result<Vec<(String, Executor)>, GenericError> {
    let secrets = Arc::new(SecretLookup::environment_only());
    let chain =
        AwsCredentialChain::from_environment(env.clone(), client, secrets).map_err(internal)?;
    let aws = BedrockSdkCall::from_environment(&env, chain, SystemTime::now).map_err(internal)?;
    let ports = PassthroughPorts {
        aws: Arc::new(aws),
        counter: CollectedCounter::bundled()
            .ok_or_else(|| status(Some(500), "missing tokenizer".to_owned()))?,
    };
    let runtime = PassthroughRuntime {
        correlation: CorrelationSettings::default(),
        clock,
        ids: Arc::new(SystemIds),
    };
    let routes = passthrough_executors(client.clone(), env, ports, success, runtime);
    Ok(routes)
}
pub(in crate::router_call::endpoints) enum Relay {
    Http(Box<PassthroughRelay>),
    Events(Box<dyn PayloadSource>),
    Synthetic(IntoIter<Vec<u8>>, Cell<Option<Box<Json>>>),
    Live(Box<BilledStream>),
    Text(Box<TextStream>),
}
impl Relay {
    pub(in crate::router_call::endpoints) fn synthetic(
        items: Vec<Vec<u8>>,
    ) -> Result<Self, GenericError> {
        let terminal = items
            .last()
            .filter(|bytes| bytes.len() > ApiLimits::default().max_event_bytes)
            .map(|bytes| serde_json::from_slice(bytes))
            .transpose()
            .map_err(internal)?;
        Ok(Self::Synthetic(items.into_iter(), Cell::new(terminal)))
    }
}
#[async_trait]
impl GenericStream for Relay {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let source: &mut dyn PayloadSource = match self {
            Self::Text(stream) => return stream.next_chunk().await,
            Self::Events(stream) => stream.as_mut(),
            Self::Synthetic(items, _) => return Ok(items.next()),
            Self::Live(stream) => stream.as_mut(),
            Self::Http(stream) => return stream.next_chunk().await.map_err(internal),
        };
        while let Some(item) = source.next_payload().await {
            let chunk = item.map_err(|error| match error {
                SourceFailure::Transport(failure) => status(None, failure.message),
                SourceFailure::Decode(message) => status(Some(502), message),
            })?;
            if chunk == b"[DONE]" {
                return Ok(None);
            }
            if !chunk.is_empty() {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
    async fn close(&mut self) {
        match self {
            Self::Http(source) => source.aclose().await,
            Self::Events(_) | Self::Live(_) | Self::Text(_) | Self::Synthetic(_, _) => {
                *self = Self::Events(Box::new(PrefetchedSource::default()));
            }
        }
    }
    fn hidden_params(&self) -> HiddenParams {
        match self {
            Self::Http(source) => source.hidden_params.clone(),
            Self::Events(_) | Self::Live(_) | Self::Text(_) | Self::Synthetic(_, _) => {
                HiddenParams::new()
            }
        }
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        let terminal = match self {
            Self::Text(stream) => stream.terminal.take()?,
            Self::Live(stream) => stream.terminal.take()?,
            Self::Synthetic(items, event) if items.as_slice().is_empty() => *event.take()?,
            Self::Synthetic(_, _) | Self::Events(_) | Self::Http(_) => return None,
        };
        Some(vec![terminal])
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        None
    }
}

// Assembly also builds the unobserved compaction router. Only the public router has deployment callbacks.
pub(in crate::router_call) fn install(
    assembled: &mut Assembled,
    caches: &RouterCaches,
) -> Result<(), GenericError> {
    let services = &mut assembled.endpoints;
    let settings = &services.parts.completion.settings;
    let clock = &services.parts.completion.parts.clock;
    let session = &assembled.session;
    let success = handler(caches, &services.source, clock);
    let env = session.environment.clone();
    let mut entries = routes(&session.client, Arc::clone(clock), env, Some(success))?;
    let mut plans = Settings::default();
    for value in [
        &settings.fallbacks,
        &settings.context_window_fallbacks,
        &settings.content_policy_fallbacks,
    ] {
        if let Json::List(chains) = value {
            for chain in chains {
                plans.fallbacks.push(super::convert(chain)?);
            }
        }
    }
    let catalog = assembled.router.catalog_snapshot();
    let models = catalog.models.iter().map(|model| &model.litellm_params);
    let deployments = models.chain([&settings.default_litellm_params]);
    guard(&mut entries, deployments, &plans);
    services
        .entries
        .retain(|(name, _)| name != ALLM_PASSTHROUGH_ROUTE);
    services.entries.extend(entries);
    Ok(())
}
