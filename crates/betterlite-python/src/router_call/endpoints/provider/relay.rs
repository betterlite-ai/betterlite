use super::{
    Arc, BTreeMap, Executor, GenericError, Json, ProxiedClient, SystemTime, WrapperClock,
    async_trait, failed,
};
use crate::completion::ports::SystemIds;
use betterlite_bedrock::{
    credentials::chain::AwsCredentialChain, passthrough::sdk_call::BedrockSdkCall,
};
use betterlite_core::api::passthrough_call::{PassthroughRelay, ports::PassthroughPorts};
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_models::decisions::HiddenParams;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_passthrough::{PassthroughRuntime, passthrough_executors};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use pyo3::prelude::*;
use tokio::task::block_in_place;

pub(super) fn routes(
    client: &ProxiedClient,
    clock: Arc<dyn WrapperClock>,
    env: BTreeMap<String, String>,
) -> Result<Vec<(String, Executor)>, GenericError> {
    let secrets = Arc::new(SecretLookup::environment_only());
    let chain =
        AwsCredentialChain::from_environment(env.clone(), client, secrets).map_err(failed)?;
    let aws = BedrockSdkCall::from_environment(&env, chain, SystemTime::now).map_err(failed)?;
    let ports = PassthroughPorts {
        aws: Arc::new(aws),
        counter: CollectedCounter::bundled().ok_or_else(|| failed("missing tokenizer"))?,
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
    Events(Py<PyAny>),
}

#[async_trait]
impl GenericStream for Relay {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let stream = match self {
            Self::Events(events) => events,
            Self::Http(source) => return source.next_chunk().await.map_err(failed),
        };
        let chunk: PyResult<Option<String>> =
            block_in_place(|| Python::attach(|py| stream.call_method0(py, "chunk")?.extract(py)));
        Ok(chunk.map_err(failed)?.map(String::into_bytes))
    }
    async fn close(&mut self) {
        match self {
            Self::Http(source) => source.aclose().await,
            Self::Events(stream) => block_in_place(|| {
                Python::attach(|py| {
                    if let Err(error) = stream.call_method0(py, "close") {
                        error.write_unraisable(py, Some(stream.bind(py)));
                    }
                });
            }),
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
