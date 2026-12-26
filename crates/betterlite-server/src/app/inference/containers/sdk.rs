mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::handler::GenericCollectionHandler;
use betterlite_core::api::container_create_list::{
    ContainerCallDeps, ContainerCreateCall, ContainerListCall, acreate_container,
};
use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_router_calls::types::{
    ContainerReply, ContainerRouteType, ContainerSdkError,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::tool_fees::scalar::code_interpreter_fee;
use betterlite_openai::containers::costs::ContainerCosts;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_sdk::router_container::client::ContainerClient;
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::stack::{
    Configs, NoPreCall, SessionClock, SessionIds, logging_state,
};
use betterlite_sdk::router_container::transport::AsyncTransport;
use rust_decimal::Decimal;

use crate::state::ServerState;

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(DEFAULT_TIMEOUT_SECONDS);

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
    state: Arc<ServerState>,
    costs: Arc<dyn ContainerCosts>,
    timeout: f64,
}

fn argument(key: &str, expected: &'static str) -> ContainerSdkError {
    ContainerSdkError::Argument {
        key: key.to_owned(),
        expected,
    }
}

fn create_logging(
    client: &ContainerClient,
    id: Option<&str>,
) -> Result<Mutex<LoggingState>, ContainerSdkError> {
    let endpoint = ContainerRouteType::Create.name();
    let name = endpoint.strip_prefix('a').unwrap_or(endpoint);
    logging_state(name, id, &client.redactor, &SessionIds, &client.clock)
        .map_err(|_error| argument("litellm_call_id", "a valid logging context"))
}

fn collection_timeout(seconds: Option<f64>) -> Result<Option<Duration>, ContainerSdkError> {
    seconds
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_error| argument("timeout", "seconds"))
}

impl Upstream {
    pub(super) fn new(state: &Arc<ServerState>) -> Self {
        let timeout = state
            .config
            .litellm_settings
            .request_timeout
            .unwrap_or(state.config.sections.routing_timeouts.global.seconds);
        Self {
            state: Arc::clone(state),
            costs: Arc::new(SessionPrice::from_state(state)),
            timeout,
        }
    }

    fn configs(&self) -> Configs {
        let sections = &self.state.config.sections;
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
        Configs::new(
            sections.openai_credentials.clone(),
            globals,
            resources.openai_api_key.clone(),
            Arc::clone(&self.costs),
        )
    }

    fn client(&self, timeout: Option<Duration>) -> Result<ContainerClient, ContainerSdkError> {
        let deadline = match timeout.filter(|duration| !duration.is_zero()) {
            Some(duration) => duration,
            None => Duration::try_from_secs_f64(self.timeout)
                .map_err(|_error| argument("timeout", "seconds"))?,
        };
        Ok(ContainerClient {
            configs: self.configs(),
            transport: AsyncTransport {
                client: self.state.shared.client.clone(),
                deadline,
            },
            timeout_seconds: self.timeout,
            redactor: Arc::clone(&self.state.redactor),
            clock: SessionClock::start(),
        })
    }
}

#[async_trait]
impl ContainerSdk for Upstream {
    // The SDK's public JSON skips hidden_params, which the proxy needs until it builds cost headers.
    async fn create(&self, call: ContainerCreateCall) -> Result<JsonValue, ContainerSdkError> {
        let client = self.client(collection_timeout(call.timeout)?)?;
        let logging = create_logging(&client, call.litellm_call_id.as_deref())?;
        let handler = GenericCollectionHandler {
            source: client.transport,
            hook: NoPreCall,
        };
        let deps = ContainerCallDeps {
            logging: &logging,
            redactor: &client.redactor,
            request_timeout_seconds: client.timeout_seconds,
        };
        let answer = acreate_container(&handler, &client.configs, deps, &call)
            .await
            .map_err(|failure| ContainerSdkError::Class(failure.class))?;
        let mut reply = serde_json::to_value(&answer).map_err(|error| {
            tracing::error!(%error, "container reply encoding failed");
            argument("reply", "a JSON value")
        })?;
        if let JsonValue::Object(fields) = &mut reply {
            fields.insert(
                "_hidden_params".to_owned(),
                JsonValue::Object(answer.hidden_params),
            );
        }
        Ok(reply)
    }

    async fn list(&self, call: ContainerListCall) -> Result<JsonValue, ContainerSdkError> {
        self.client(collection_timeout(call.timeout)?)?
            .list(call)
            .await
    }

    async fn retrieve(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.client(call.timeout)?.retrieve(call).await
    }

    async fn delete(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.client(call.timeout)?.delete(call).await
    }

    async fn file_call(
        &self,
        endpoint: &str,
        call: ContainerFileCall,
    ) -> Result<ContainerReply, ContainerSdkError> {
        self.client(call.timeout)?.file_call(endpoint, call).await
    }

    async fn list_files(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        self.client(call.timeout)?.list_files(call).await
    }

    async fn upload_file(&self, call: ContainerFileCall) -> Result<JsonValue, ContainerSdkError> {
        let timeout = call.timeout.unwrap_or(UPLOAD_TIMEOUT);
        self.client(Some(timeout))?.upload_file(call).await
    }
}
