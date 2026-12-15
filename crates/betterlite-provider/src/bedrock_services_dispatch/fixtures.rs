use super::{BedrockServicesResult as Output, DispatchError, Operation, dispatch};
use crate::{
    bedrock_interactive_dispatch::http::{LeafReply, LeafRequest, LeafTransport},
    bedrock_other_dispatch::test_support::source::Source,
};
use betterlite_bedrock::{
    batch_call::transport::{
        ClientConfig, ControlPlaneFactory, ControlPlaneReply, ControlPlaneRequest,
        ControlPlaneTransport,
    },
    bedrock_embedding_io::transport::TransferError,
    credentials::CredentialSource,
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::{
    catalog::ModelCatalog, json_provider_registry::JSONProviderRegistry,
    provider_defaults_a::policies::ProviderPolicies,
    provider_defaults_b::globals::GlobalCredentials, resolution::ResolutionContext,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::ready,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

mod bindings;
mod calls;
mod images;

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Action {
    Upload(String),
    Metadata,
    Content(String),
    Delete(String),
    List,
    Create(String),
    ListBatches,
    Images {
        url: String,
        data: Option<String>,
        batch: bool,
    },
    #[serde(untagged)]
    Job(Job),
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Job {
    Retrieve(String),
    Status(String),
    Cancel(String),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub status: u16,
    pub body: String,
}

#[derive(Default)]
struct Capture {
    sent: Vec<ControlPlaneRequest>,
    replies: VecDeque<Reply>,
}

#[derive(Clone, Default)]
pub struct Fixture(Arc<Mutex<Capture>>);

impl Fixture {
    #[must_use]
    pub fn new(replies: &[Reply]) -> Self {
        let mut capture = Capture::default();
        capture.replies.extend(replies.iter().cloned());
        Self(Arc::new(Mutex::new(capture)))
    }

    #[must_use]
    pub fn sent(&self) -> Vec<ControlPlaneRequest> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sent
            .clone()
    }

    pub async fn execute(&self, action: &Action) -> Result<Output, DispatchError> {
        self.execute_as(action, "AKIDEXAMPLE", &Source::new(Probe::identity()))
            .await
    }

    pub async fn execute_as<Resolver>(
        &self,
        action: &Action,
        identity: &str,
        source: &Resolver,
    ) -> Result<Output, DispatchError>
    where
        Resolver: CredentialSource,
    {
        let environment = BTreeMap::new();
        let resolution = ResolutionContext {
            catalog: &ModelCatalog::default(),
            known_model_names: &BTreeSet::new(),
            custom_providers: &BTreeSet::new(),
            environment: &environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };

        calls::run(self, action, source, identity, &resolution).await
    }
}
impl ControlPlaneFactory for Fixture {
    type Client = Self;
    fn client(&self, _config: ClientConfig<'_>) -> Self {
        self.clone()
    }
}
impl ControlPlaneTransport for Fixture {
    fn send(
        &self,
        request: ControlPlaneRequest,
    ) -> impl Future<Output = Result<ControlPlaneReply, TransferError>> + Send {
        let mut capture = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        capture.sent.push(request);
        let reply = capture.replies.pop_front();
        drop(capture);
        ready(
            reply
                .map(|item| ControlPlaneReply {
                    status: item.status,
                    body: item.body.into_bytes(),
                    headers: Vec::new(),
                })
                .ok_or(TransferError::Timeout {
                    elapsed: Duration::ZERO,
                }),
        )
    }
}
impl LeafTransport for Fixture {
    fn send(
        &self,
        request: LeafRequest,
    ) -> Pin<Box<dyn Future<Output = Result<LeafReply, TransportError>> + Send + '_>> {
        let mut capture = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        capture.sent.push(ControlPlaneRequest {
            method: request.method,
            url: request.url,
            headers: request
                .headers
                .into_iter()
                .filter_map(|(name, value)| Some((name, value?)))
                .collect(),
            body: request.body,
        });
        let reply = capture.replies.pop_front().unwrap_or(Reply {
            status: 500,
            body: String::new(),
        });
        drop(capture);
        Box::pin(ready(Ok(LeafReply {
            status: reply.status,
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: reply.body.into_bytes(),
            chunks: Vec::new(),
        })))
    }
}

pub struct Probe;

#[derive(Default)]
pub struct Images {
    mapped: BTreeMap<String, String>,
    batch: bool,
}
