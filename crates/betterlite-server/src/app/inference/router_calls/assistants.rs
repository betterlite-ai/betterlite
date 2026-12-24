use crate::api::assistant_dispatch::AssistantDispatcher;
use crate::api::assistant_dispatch::client::{AssistantClient, SuppliedClass};
use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::assistant_dispatch::outcome::AssistantOutcome;
use crate::api::assistant_dispatch::request::AssistantRequest;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::assistant_run_sdk::service::RunOutcome;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::thread_runs::error::ThreadRunsError;
use betterlite_openai::thread_runs::stream::{RunEventStream, RunStream};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Assistants};
use futures_util::StreamExt as _;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

pub(super) struct AssistantAdapter(pub(super) Weak<ServerState>);

#[derive(Deserialize)]
struct Arguments {
    operation: AssistantOperation,
    client: Option<Client>,
    #[serde(flatten)]
    data: BTreeMap<String, Json>,
}
#[derive(Deserialize)]
struct Client {
    class: SuppliedClass,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    api_version: Option<String>,
    timeout: Option<f64>,
    max_retries: Option<i64>,
    organization: Option<String>,
}
impl From<Client> for AssistantClient {
    fn from(value: Client) -> Self {
        Self {
            class: value.class,
            api_key: value.api_key,
            api_base: value.api_base,
            api_version: value.api_version,
            timeout: value.timeout,
            max_retries: value.max_retries,
            organization: value.organization,
        }
    }
}

#[async_trait]
impl Assistants for AssistantAdapter {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        let server = self
            .0
            .upgrade()
            .ok_or_else(|| GenericError::from(plain_error("router closed")))?;
        let wire = serde_json::to_vec(&request.args)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let mut args: Arguments = serde_json::from_slice(&wire)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let path = args
            .operation
            .installed()
            .1
            .and_then(|key| args.data.remove(key));
        let id = match &path {
            Some(Json::Text(value)) => Some(value.as_str()),
            Some(Json::Null) | None => None,
            Some(Json::List(_) | Json::Object(_) | Json::Number(_) | Json::Bool(_)) => {
                return Err(GenericError::from(plain_error(
                    "assistant or thread id must be text",
                )));
            }
        };
        let call = AssistantRequest {
            operation: args.operation,
            data: &args.data,
            thread_id: id,
            assistant_id: id,
            client: args.client.map(AssistantClient::from),
            event_handler: None,
        };
        dispatch(&server, &call).await
    }
}

async fn dispatch(server: &ServerState, request: &AssistantRequest<'_>) -> Answer {
    let resolution = ResolutionContext {
        catalog: &server.shared.bundled_catalog,
        known_model_names: &BTreeSet::new(),
        custom_providers: &BTreeSet::new(),
        environment: &server.shared.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(&server.config),
    };
    let sections = &server.config.sections;
    let dispatcher = AssistantDispatcher {
        settings: &sections.assistant_settings,
        resources: &sections.resource_sdk_settings,
        azure: &sections.azure_endpoints,
        environment: &server.shared.environment,
        sources: NoSources,
        resolution: &resolution,
        redactor: &server.executor.redactor,
        transport: Arc::new(server.shared.client.clone()),
        limits: ApiLimits::default(),
    };
    let answer = dispatcher
        .dispatch(request)
        .await
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    outcome(answer).await
}

async fn outcome(answer: AssistantOutcome<RunStream<ProxiedClient>>) -> Answer {
    let bytes = match answer {
        AssistantOutcome::Assistant(value) => serde_json::to_vec(&value),
        AssistantOutcome::Assistants(value) => serde_json::to_vec(&value),
        AssistantOutcome::Deleted(value) => serde_json::to_vec(&value),
        AssistantOutcome::Thread(value) => serde_json::to_vec(&value),
        AssistantOutcome::Message(value) => serde_json::to_vec(&value),
        AssistantOutcome::Messages(value) => serde_json::to_vec(&value),
        AssistantOutcome::Run(RunOutcome::Polled(value)) => serde_json::to_vec(&value),
        AssistantOutcome::Run(RunOutcome::Streaming(stream)) => {
            let events = stream
                .events()
                .await
                .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
            return Ok(stream_outcome(events));
        }
    }
    .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    Ok(GenericOutcome::Json(
        serde_json::from_slice(&bytes)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?,
    ))
}

pub(super) fn stream_outcome(events: RunEventStream) -> GenericOutcome {
    let items = events
        .map(|event| {
            event
                .and_then(|value| serde_json::to_string(&value).map_err(ThreadRunsError::Malformed))
                .map(StreamItem::Text)
                .map_err(|error| StreamFailure {
                    message: error.to_string(),
                    error_type: FailureType::Missing,
                    param: FailureParam::Missing,
                    status_code: None,
                    code: None,
                    body: None,
                    kind: FailureKind::Other,
                })
        })
        .boxed();
    GenericOutcome::Stream(Box::new(SourceStream {
        items,
        hidden: HiddenParams::new(),
    }))
}
