use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_core::api::agents::collection::creation::acreate;
use betterlite_core::api::agents::collection::listing::alist;
use betterlite_core::api::agents::collection::{AgentCollection, AgentCreation, AgentListing};
use betterlite_core::api::agents::item::logging::AgentHttpLogging;
use betterlite_core::api::agents::item::{
    AgentItemDeps, AgentItemRequest, adelete, aget, alist_versions,
};
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Logging;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_vertex::studio_agents::config::GeminiAgentsConfig;
use serde::Serialize;
use tokio::sync::Mutex;

use super::AgentSetup;
use super::arguments::AgentArguments;
use crate::api::agents::collection_routes::processing::AgentOperation;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{Context, MessagesCallError};
use crate::state::ServerState;

// a value the proxy holds that the call cannot use, which LiteLLM would raise as a plain exception
const INTERNAL: u16 = 500;

// litellm.interactions.agents' async function for one request. The steps take only the data, so this call's logging state rides in the dispatch and the steps are built per call.
pub(super) struct AgentDirectCall {
    pub(super) operation: AgentOperation,
    pub(super) state: Arc<ServerState>,
    pub(super) setup: Arc<AgentSetup>,
    // the async guard may cross the SDK call's awaits, and a call the during-call hook ends leaves the state in place
    pub(super) logging: Mutex<LoggingState>,
}

// what one SDK call writes into: its own clients, the request's logging state and the pre/post record _make_logging_obj fills
struct CallParts<'call> {
    clients: &'call mut HttpClients,
    logging: &'call mut LoggingState,
    http: &'call mut Logging,
}

// acreate and alist, which take the collection's dependencies
#[derive(Clone, Copy)]
enum CollectionCall {
    Create,
    List,
}

// aget, adelete and alist_versions, which share the named-agent request
#[derive(Clone, Copy)]
enum ItemCall {
    Get,
    Delete,
    Versions,
}

#[async_trait]
impl MessagesDispatch for AgentDirectCall {
    // this call locks its own logging state, so the route passes it no pre-call state
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<StdMutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let arguments = AgentArguments::bind(data)?;
        let mut logging = self.logging.lock().await;
        let mut clients = HttpClients::new(
            self.setup.tls.clone(),
            Arc::clone(&self.state.shared.client.policy),
        );
        let mut http = Logging::default();
        let parts = CallParts {
            clients: &mut clients,
            logging: &mut logging,
            http: &mut http,
        };
        let body = match self.operation {
            AgentOperation::Create => {
                self.collection(CollectionCall::Create, &arguments, parts)
                    .await
            }
            AgentOperation::List => {
                self.collection(CollectionCall::List, &arguments, parts)
                    .await
            }
            AgentOperation::Get => self.item(ItemCall::Get, &arguments, parts).await,
            AgentOperation::Delete => self.item(ItemCall::Delete, &arguments, parts).await,
            AgentOperation::ListVersions => self.item(ItemCall::Versions, &arguments, parts).await,
        }?;
        // LiteLLM's agent handler sets no hidden params on the record
        Ok(MessagesOutcome::Message {
            body,
            hidden: JsonMap::new(),
        })
    }
}

impl AgentDirectCall {
    async fn collection(
        &self,
        call: CollectionCall,
        arguments: &AgentArguments,
        parts: CallParts<'_>,
    ) -> Result<JsonMap, MessagesCallError> {
        let mut records = AgentHttpLogging(parts.http);
        let collection = AgentCollection {
            config: &self.setup.config,
            clients: parts.clients,
            logging: parts.logging,
            records: &mut records,
            redactor: &self.state.executor.redactor,
            request_timeout: collection_timeout(self.setup.request_timeout)?,
        };
        collection_call(collection, call, arguments).await
    }

    async fn item(
        &self,
        call: ItemCall,
        arguments: &AgentArguments,
        parts: CallParts<'_>,
    ) -> Result<JsonMap, MessagesCallError> {
        let request = AgentItemRequest {
            name: arguments.text_name()?,
            custom_llm_provider: arguments.custom_llm_provider.as_deref(),
            extra_headers: arguments.extra_headers.clone().unwrap_or_default(),
            timeout: arguments.timeout()?,
            request_timeout: self.setup.request_timeout,
            kwargs: &arguments.kwargs,
        };
        let deps = AgentItemDeps {
            clients: parts.clients,
            logging: parts.logging,
            http: parts.http,
            redactor: &self.state.executor.redactor,
        };
        let config = &self.setup.config;
        match call {
            ItemCall::Get => answered(
                aget(config, deps, &request)
                    .await
                    .map_err(|failed| failed.class),
            ),
            ItemCall::Delete => answered(
                adelete(config, deps, &request)
                    .await
                    .map_err(|failed| failed.class),
            ),
            ItemCall::Versions => answered(
                alist_versions(config, deps, &request)
                    .await
                    .map_err(|failed| failed.class),
            ),
        }
    }
}

// acreate and alist share the provider, the caller's headers, the timeout and the kwargs; create adds the agent fields
async fn collection_call(
    collection: AgentCollection<'_, GeminiAgentsConfig>,
    call: CollectionCall,
    arguments: &AgentArguments,
) -> Result<JsonMap, MessagesCallError> {
    let custom_llm_provider = arguments.custom_llm_provider.as_deref();
    let extra_headers = arguments.extra_headers.clone().unwrap_or_default();
    let timeout = arguments.timeout()?;
    let kwargs = &arguments.kwargs;
    match call {
        CollectionCall::Create => {
            let creation = AgentCreation {
                name: arguments.text_name()?,
                base_agent: arguments.base_agent.as_deref(),
                instructions: arguments.instructions.as_deref(),
                base_environment: arguments.base_environment.as_ref(),
                custom_llm_provider,
                extra_headers,
                extra_body: arguments.extra_body.as_ref(),
                timeout,
                kwargs,
            };
            let created = acreate(collection, creation).await;
            answered(created.map_err(|failed| failed.class))
        }
        CollectionCall::List => {
            let listing = AgentListing {
                custom_llm_provider,
                extra_headers,
                timeout,
                kwargs,
            };
            let listed = alist(collection, listing).await;
            answered(listed.map_err(|failed| failed.class))
        }
    }
}

// acreate and alist hand litellm.request_timeout to httpx as a Duration, which a negative or endless value is not
fn collection_timeout(timeout: RequestTimeout) -> Result<Duration, MessagesCallError> {
    Duration::try_from_secs_f64(timeout.seconds).map_err(|error| {
        MessagesCallError::Context(Context {
            status: INTERNAL,
            message: format!("litellm.request_timeout is no usable timeout: {error}"),
        })
    })
}

// the record as the JSON object the handler returns; a class keeps its status for the exception mapping
fn answered<Record>(outcome: Result<Record, ErrorClass>) -> Result<JsonMap, MessagesCallError>
where
    Record: Serialize,
{
    let record = outcome.map_err(|class| class_failure(&class))?;
    serde_json::to_value(record)
        .and_then(serde_json::from_value::<JsonMap>)
        .map_err(|error| {
            MessagesCallError::Context(Context {
                status: INTERNAL,
                message: format!("the agent record is not a JSON object: {error}"),
            })
        })
}
