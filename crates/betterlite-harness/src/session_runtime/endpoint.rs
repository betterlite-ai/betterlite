use std::future::Future;
use std::io;
use std::sync::Arc;

use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::context::{EndpointAccess, GatewayTarget};
use crate::endpoint::cost::CostPerToken;
use crate::endpoint::random::RandomBytes;
use crate::endpoint::{EndpointSetup, ModelEndpoint};
use crate::relay::gateway::GatewaySend;
use crate::relay::sdk::SdkCalls;
use crate::serve::EndpointServer;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::{Harness, JsonObject, Usage};

#[derive(Clone, Debug)]
pub struct EndpointRequest {
    pub harness: Harness,
    pub model: Option<String>,
    pub gateway: Option<GatewayTarget>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub metadata: JsonObject,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageCounters {
    pub usage: Usage,
    pub cost: Decimal,
}

pub trait RunningEndpoint: Send {
    fn access(&self) -> EndpointAccess;
    fn usage_counters(&self) -> UsageCounters;
    fn stop(&mut self) -> impl Future<Output = Result<(), SessionRuntimeError>> + Send;
}

pub trait SessionEndpoints: Send + Sync {
    type Running: RunningEndpoint;

    fn open(
        &self,
        request: EndpointRequest,
    ) -> impl Future<Output = Result<Self::Running, SessionRuntimeError>> + Send;
}

pub struct ServedEndpoints {
    pub calls: Arc<dyn SdkCalls>,
    pub gateway: Option<Arc<dyn GatewaySend>>,
    pub prices: Arc<dyn CostPerToken>,
    pub random: Arc<dyn RandomBytes>,
}

pub struct ServedEndpoint {
    pub(crate) server: EndpointServer,
}

impl SessionEndpoints for ServedEndpoints {
    type Running = ServedEndpoint;

    async fn open(&self, request: EndpointRequest) -> Result<ServedEndpoint, SessionRuntimeError> {
        let setup = EndpointSetup {
            harness: request.harness,
            model: request.model,
            gateway: request.gateway,
            api_key: request.api_key,
            api_base: request.api_base,
            metadata: request.metadata,
        };
        let endpoint = ModelEndpoint::new(setup, Arc::clone(&self.prices), self.random.as_ref())
            .map_err(|source| SessionRuntimeError::Endpoint {
                source: io::Error::other(source),
            })?;
        let server = EndpointServer::start(
            Arc::new(endpoint),
            self.gateway.clone(),
            Arc::clone(&self.calls),
        )
        .await
        .map_err(|source| SessionRuntimeError::Endpoint {
            source: io::Error::other(source),
        })?;
        Ok(ServedEndpoint { server })
    }
}

impl RunningEndpoint for ServedEndpoint {
    fn access(&self) -> EndpointAccess {
        EndpointAccess {
            url: self.server.url.clone(),
            port: self.server.port,
            token: self.server.endpoint.token.clone(),
            model: self.server.endpoint.model.clone(),
        }
    }

    fn usage_counters(&self) -> UsageCounters {
        UsageCounters {
            usage: self.server.endpoint.usage(),
            cost: self.server.endpoint.cost(),
        }
    }

    async fn stop(&mut self) -> Result<(), SessionRuntimeError> {
        self.server
            .stop()
            .await
            .map_err(|source| SessionRuntimeError::Endpoint {
                source: io::Error::other(source),
            })
    }
}
