mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::handler::GenericCollectionHandler;
use betterlite_core::api::container_create_list::{
    ContainerCallDeps, ContainerCreateCall, ContainerListCall, acreate_container, alist_containers,
};
use betterlite_core::api::container_file_endpoints::ContainerFileEndpoints;
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_resource_http::ContainerResourceHandler;
use betterlite_core::api::container_resource_ops::ContainerOperations;
use betterlite_core::api::container_router_calls::types::ContainerRouteType::{Create, List};
use betterlite_core::api::container_router_calls::types::{
    ContainerReply, ContainerRouteType, ContainerSdkError,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::tool_fees::scalar::code_interpreter_fee;
use betterlite_openai::containers::container_file_http::{
    ContainerFileReply, GenericContainerHandler,
};
use betterlite_openai::containers::costs::ContainerCosts;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::stack::{
    Configs, Decoder, NoPreCall, SessionClock, SessionIds, logging_state,
};
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Serialize;

use super::input::resource_request;
use super::transport::Pool;
use crate::state::ServerState;

#[derive(Debug)]
struct SessionPrice(Decimal);

impl ContainerCosts for SessionPrice {
    fn code_interpreter_cost(&self, sessions: u32, _provider: &str) -> Decimal {
        self.0
            .checked_mul(Decimal::from(sessions))
            .unwrap_or(Decimal::ZERO)
    }
}

pub(super) struct Upstream {
    configs: Configs,
    client: ProxiedClient,
    redactor: Arc<Redactor>,
    clock: SessionClock,
    timeout: f64,
}

fn argument(key: &str, expected: &'static str) -> ContainerSdkError {
    ContainerSdkError::Argument {
        key: key.to_owned(),
        expected,
    }
}

enum CollectionRequest<'call> {
    Create(&'call ContainerCreateCall),
    List(&'call ContainerListCall),
}

type Collection<'call> = (
    GenericCollectionHandler<Pool, NoPreCall>,
    ContainerCallDeps<'call>,
);

fn encode<T: Serialize>(answer: T) -> Result<JsonValue, ContainerSdkError> {
    serde_json::to_value(answer).map_err(|error| {
        tracing::error!(%error, "container reply encoding failed");
        argument("reply", "a JSON value")
    })
}

impl Upstream {
    pub(super) fn new(state: &ServerState) -> Self {
        let sections = &state.config.sections;
        let price = state
            .cost_service
            .service
            .as_ref()
            .ok()
            .and_then(|service| {
                code_interpreter_fee(Some(1), Some("openai"), None, &service.lookup).ok()
            })
            .unwrap_or(Decimal::ZERO);
        let key = state
            .shared
            .environment
            .get("OPENAI_API_KEY")
            .filter(|value| !value.is_empty())
            .map(|value| SecretString::from(value.as_str()));
        let configs = Configs::new(
            sections.openai_credentials.clone(),
            LiteLlmGlobals::default(),
            key,
            Arc::new(SessionPrice(price)),
        );
        Self {
            configs,
            client: state.shared.client.clone(),
            redactor: Arc::clone(&state.redactor),
            clock: SessionClock::start(),
            timeout: state
                .config
                .litellm_settings
                .request_timeout
                .unwrap_or(sections.routing_timeouts.global.seconds),
        }
    }

    fn logging(
        &self,
        route: &str,
        id: Option<&str>,
    ) -> Result<Mutex<LoggingState>, ContainerSdkError> {
        let name = route.strip_prefix('a').unwrap_or(route);
        logging_state(name, id, &self.redactor, &SessionIds, &self.clock)
            .map_err(|_error| argument("litellm_call_id", "a valid logging context"))
    }

    fn pool(&self, timeout: Option<Duration>) -> Result<Pool, ContainerSdkError> {
        let deadline = match timeout.filter(|duration| !duration.is_zero()) {
            Some(duration) => duration,
            None => Duration::try_from_secs_f64(self.timeout)
                .map_err(|_error| argument("timeout", "seconds"))?,
        };
        Ok(Pool {
            client: self.client.clone(),
            deadline,
        })
    }

    fn collection<'call>(
        &'call self,
        logging: &'call Mutex<LoggingState>,
        seconds: Option<f64>,
    ) -> Result<Collection<'call>, ContainerSdkError> {
        let timeout = seconds
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_error| argument("timeout", "seconds"))?;
        let handler = GenericCollectionHandler {
            source: self.pool(timeout)?,
            hook: NoPreCall,
        };
        let deps = ContainerCallDeps {
            logging,
            redactor: &self.redactor,
            request_timeout_seconds: self.timeout,
        };
        Ok((handler, deps))
    }

    async fn send_collection(
        &self,
        request: CollectionRequest<'_>,
    ) -> Result<JsonValue, ContainerSdkError> {
        let (route, id, timeout) = match request {
            CollectionRequest::Create(call) => (Create, &call.litellm_call_id, call.timeout),
            CollectionRequest::List(call) => (List, &call.litellm_call_id, call.timeout),
        };
        let logging = self.logging(route.name(), id.as_deref())?;
        let (handler, deps) = self.collection(&logging, timeout)?;
        match request {
            CollectionRequest::Create(call) => {
                let answer = acreate_container(&handler, &self.configs, deps, call)
                    .await
                    .map_err(|failure| ContainerSdkError::Class(failure.class))?;
                let mut reply = encode(&answer)?;
                if let JsonValue::Object(fields) = &mut reply {
                    fields.insert(
                        "_hidden_params".to_owned(),
                        JsonValue::Object(answer.hidden_params),
                    );
                }
                Ok(reply)
            }
            CollectionRequest::List(call) => {
                let page = alist_containers(&handler, &self.configs, deps, call)
                    .await
                    .map_err(|failure| ContainerSdkError::Class(failure.class))?;
                encode(page)
            }
        }
    }

    async fn resource(
        &self,
        call: ContainerFileCall,
        route: ContainerRouteType,
    ) -> Result<JsonValue, ContainerSdkError> {
        let logging = self.logging(route.name(), call.litellm_call_id.as_deref())?;
        let handler = ContainerResourceHandler {
            clients: self.pool(call.timeout)?,
            logging: NoPreCall,
        };
        let operations = ContainerOperations {
            handler: &handler,
            decoder: &Decoder,
            configs: &self.configs,
            logging: &logging,
            redactor: &self.redactor,
            request_timeout_seconds: self.timeout,
        };
        let request = resource_request(&call)?;
        if route == ContainerRouteType::Delete {
            let removed = operations
                .adelete_container(&request)
                .await
                .map_err(|failure| ContainerSdkError::Class(failure.class))?;
            encode(removed)
        } else {
            let container = operations
                .aretrieve_container(&request)
                .await
                .map_err(|failure| ContainerSdkError::Class(failure.class))?;
            encode(container)
        }
    }

    async fn file_json(
        &self,
        route: ContainerRouteType,
        call: ContainerFileCall,
    ) -> Result<JsonValue, ContainerSdkError> {
        match self.file_call(route.name(), call).await? {
            ContainerReply::Json(value) => Ok(value),
            ContainerReply::Bytes(_) => Err(argument("reply", "a JSON object")),
        }
    }
}

#[async_trait]
impl ContainerSdk for Upstream {
    async fn create(&self, call: ContainerCreateCall) -> Result<JsonValue, ContainerSdkError> {
        self.send_collection(CollectionRequest::Create(&call)).await
    }

    async fn list(&self, call: ContainerListCall) -> Result<JsonValue, ContainerSdkError> {
        self.send_collection(CollectionRequest::List(&call)).await
    }

    async fn retrieve(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.resource(call, ContainerRouteType::Retrieve).await
    }

    async fn delete(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.resource(call, ContainerRouteType::Delete).await
    }

    async fn file_call(
        &self,
        endpoint: &str,
        call: ContainerFileCall,
    ) -> Result<ContainerReply, ContainerSdkError> {
        let logging = self.logging(endpoint, call.litellm_call_id.as_deref())?;
        let handler = GenericContainerHandler {
            clients: self.pool(call.timeout)?,
            logging: NoPreCall,
        };
        let endpoints =
            ContainerFileEndpoints::new(&handler, &Decoder, &self.configs, &self.redactor)
                .map_err(|_error| argument("endpoint", "a container file operation"))?;
        let reply = endpoints
            .acontainer_file_call(endpoint, &call, &logging, self.timeout)
            .await
            .map_err(|failure| ContainerSdkError::Class(failure.class))?;
        match reply {
            ContainerFileReply::Bytes(bytes) => Ok(ContainerReply::Bytes(bytes)),
            ContainerFileReply::Raw(value) => Ok(ContainerReply::Json(value)),
            ContainerFileReply::List(list) => encode(list).map(ContainerReply::Json),
            ContainerFileReply::File(file) => encode(file).map(ContainerReply::Json),
            ContainerFileReply::Deleted(deleted) => encode(deleted).map(ContainerReply::Json),
        }
    }

    async fn list_files(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.file_json(ContainerRouteType::ListFiles, call).await
    }

    async fn upload_file(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.file_json(ContainerRouteType::UploadFile, call).await
    }
}
