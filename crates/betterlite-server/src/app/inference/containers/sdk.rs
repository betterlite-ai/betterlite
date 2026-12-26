mod files;
mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::handler::GenericCollectionHandler;
use betterlite_core::api::container_create_list::{
    ContainerCallDeps, ContainerCreateCall, ContainerListCall, acreate_container, alist_containers,
};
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
use betterlite_openai::containers::costs::ContainerCosts;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::stack::{
    Configs, Decoder, NoPreCall, SessionClock, SessionIds, logging_state,
};
use betterlite_sdk::router_container::transport::AsyncTransport;
use rust_decimal::Decimal;
use serde::Serialize;

use self::files::{direct_list, direct_upload, file_logging, generated};
use super::input::resource_request;
use crate::state::ServerState;

#[derive(Debug)]
struct SessionPrice(Decimal);

impl SessionPrice {
    fn from_state(state: &ServerState) -> Self {
        let service = state.cost_service.service.as_ref().ok();
        let price = service
            .and_then(|catalog| {
                code_interpreter_fee(Some(1), Some("openai"), None, &catalog.lookup).ok()
            })
            .unwrap_or(Decimal::ZERO);
        Self(price)
    }
}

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

#[derive(Clone, Copy)]
enum Function<'name> {
    Explicit(ContainerRouteType),
    Generated(&'name str),
}

enum CollectionRequest<'call> {
    Create(&'call ContainerCreateCall),
    List(&'call ContainerListCall),
}

type Collection<'call> = (
    GenericCollectionHandler<AsyncTransport, NoPreCall>,
    ContainerCallDeps<'call>,
);

fn encode<T>(answer: T) -> Result<JsonValue, ContainerSdkError>
where
    T: Serialize,
{
    serde_json::to_value(answer).map_err(|error| {
        tracing::error!(%error, "container reply encoding failed");
        argument("reply", "a JSON value")
    })
}

impl Upstream {
    pub(super) fn new(state: &ServerState) -> Self {
        let sections = &state.config.sections;
        let resources = &sections.resource_sdk_settings;
        let globals = LiteLlmGlobals {
            organization: resources
                .organization
                .as_ref()
                .or(resources.openai_organization.as_ref())
                .cloned(),
            api_base: resources.api_base.clone(),
            api_key: resources.api_key.clone(),
            openai_key: resources.openai_key.clone(),
        };
        let configs = Configs::new(
            sections.openai_credentials.clone(),
            globals,
            resources.openai_api_key.clone(),
            Arc::new(SessionPrice::from_state(state)),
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
        function: Function<'_>,
        id: Option<&str>,
    ) -> Result<Mutex<LoggingState>, ContainerSdkError> {
        let name = match function {
            Function::Explicit(route) => {
                let endpoint = route.name();
                endpoint.strip_prefix('a').unwrap_or(endpoint)
            }
            Function::Generated(endpoint) => endpoint,
        };
        logging_state(name, id, &self.redactor, &SessionIds, &self.clock)
            .map_err(|_error| argument("litellm_call_id", "a valid logging context"))
    }

    fn pool(&self, timeout: Option<Duration>) -> Result<AsyncTransport, ContainerSdkError> {
        let deadline = match timeout.filter(|duration| !duration.is_zero()) {
            Some(duration) => duration,
            None => Duration::try_from_secs_f64(self.timeout)
                .map_err(|_error| argument("timeout", "seconds"))?,
        };
        Ok(AsyncTransport {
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
        let logging = self.logging(Function::Explicit(route), id.as_deref())?;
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
        let logging = self.logging(Function::Explicit(route), call.litellm_call_id.as_deref())?;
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
        generated(self, endpoint, &call).await
    }

    async fn list_files(
        &self,
        mut call: ContainerFileCall,
    ) -> Result<JsonValue, ContainerSdkError> {
        let logging = file_logging(self, ContainerRouteType::ListFiles, &mut call)?;
        direct_list(self, &call, &logging).await
    }

    async fn upload_file(
        &self,
        mut call: ContainerFileCall,
    ) -> Result<JsonValue, ContainerSdkError> {
        let logging = file_logging(self, ContainerRouteType::UploadFile, &mut call)?;
        direct_upload(self, &call, &logging).await
    }
}
