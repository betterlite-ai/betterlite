use super::{
    Answer, Arc, GenericCallExecutor, GenericError, GenericRequest, Json, ProxiedClient,
    SystemTime, WrapperClock, async_trait, failed, process_environment,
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

pub(super) struct Http(pub(super) ProxiedClient, pub(super) Arc<dyn WrapperClock>);

#[async_trait]
impl GenericCallExecutor for Http {
    async fn call(&self, request: GenericRequest) -> Answer {
        let env = process_environment();
        let secrets = Arc::new(SecretLookup::environment_only());
        let chain =
            AwsCredentialChain::from_environment(env.clone(), &self.0, secrets).map_err(failed)?;
        let aws = BedrockSdkCall::from_environment(&env, chain, SystemTime::now).map_err(failed)?;
        let ports = PassthroughPorts {
            aws: Arc::new(aws),
            counter: CollectedCounter::bundled().ok_or_else(|| failed("missing tokenizer"))?,
        };
        let runtime = PassthroughRuntime {
            correlation: CorrelationSettings::default(),
            clock: Arc::clone(&self.1),
            ids: Arc::new(SystemIds),
        };
        let routes = passthrough_executors(self.0.clone(), env, ports, None, runtime);
        let (_, executor) = routes
            .into_iter()
            .find(|(name, _)| name == &request.call_type)
            .ok_or_else(|| GenericError::UnknownCallType(request.call_type.clone()))?;
        executor.call(request).await
    }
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
                })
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
