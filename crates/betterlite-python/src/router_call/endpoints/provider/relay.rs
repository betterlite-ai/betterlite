use super::{
    Arc, BTreeMap, Executor, GenericError, Json, ProxiedClient, SystemTime, WrapperClock,
    async_trait,
    error::{internal, status},
};
use crate::completion::ports::SystemIds;
use betterlite_bedrock::{
    credentials::chain::AwsCredentialChain, passthrough::sdk_call::BedrockSdkCall,
};
use betterlite_core::api::passthrough_call::{PassthroughRelay, ports::PassthroughPorts};
use betterlite_core::api::responses_stream_driver::source::{
    PayloadSource, PrefetchedSource, SourceFailure,
};
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_models::decisions::HiddenParams;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_passthrough::{PassthroughRuntime, passthrough_executors};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;

pub(super) fn routes(
    client: &ProxiedClient,
    clock: Arc<dyn WrapperClock>,
    env: BTreeMap<String, String>,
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
    let routes = passthrough_executors(client.clone(), env, ports, None, runtime);
    Ok(routes)
}

pub(in crate::router_call::endpoints) enum Relay {
    Http(Box<PassthroughRelay>),
    Events(Box<dyn PayloadSource>),
}

#[async_trait]
impl GenericStream for Relay {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let source = match self {
            Self::Events(stream) => stream,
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
            Self::Events(stream) => {
                *stream = Box::new(PrefetchedSource::default());
            }
        }
    }
    fn hidden_params(&self) -> HiddenParams {
        match self {
            Self::Http(source) => source.hidden_params.clone(),
            Self::Events(_) => HiddenParams::new(),
        }
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        None
    }
}
