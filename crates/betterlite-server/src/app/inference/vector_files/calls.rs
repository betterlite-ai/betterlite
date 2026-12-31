mod arguments;
mod collection;
pub(crate) mod destination;
pub mod failure;
mod provider;
mod tests;
mod write;

use std::sync::{Arc, Mutex};

use betterlite_core::api::vector_file_read::service::configs::FileConfigs;
use betterlite_core::api::vector_file_read::service::{ReadCall, ReadSession, SdkDeps};
use betterlite_core::api::vector_store_registry::store::{
    VectorStoreCredentials, VectorStoreRegistry,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::ExposeSecret as _;
use strum::{EnumString, IntoStaticStr, VariantArray};
use tokio::sync::OnceCell;
use uuid::Uuid;

use self::arguments::{Arguments, Collection, Item, bind};
use self::destination::Destinations;
use self::provider::{Clients, SharedLog, Source};
use self::write::Change;
use crate::credentials::registry::CredentialRegistry;
use crate::key_persistence::json::decision_from;
use crate::state::ServerState;

#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString, IntoStaticStr, VariantArray)]
pub enum FileRoute {
    #[strum(serialize = "avector_store_file_create")]
    Create,
    #[strum(serialize = "avector_store_file_list")]
    List,
    #[strum(serialize = "avector_store_file_retrieve")]
    Retrieve,
    #[strum(serialize = "avector_store_file_content")]
    Content,
    #[strum(serialize = "avector_store_file_update")]
    Update,
    #[strum(serialize = "avector_store_file_delete")]
    Delete,
}

pub struct VectorFileCalls {
    clients: Clients,
    configs: FileConfigs,
    redactor: Arc<Redactor>,
    destinations: Destinations,
    credentials: Arc<CredentialRegistry>,
    timeout: f64,
    next_id: fn() -> Uuid,
}

impl VectorFileCalls {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Self {
        let sections = &state.config.sections;
        let settings = &sections.resource_sdk_settings;
        let globals = LiteLlmGlobals {
            organization: settings
                .organization
                .as_ref()
                .or(settings.openai_organization.as_ref())
                .cloned(),
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
        };
        Self {
            clients: Clients::new(state),
            configs: FileConfigs {
                credentials: sections.openai_credentials.clone(),
                globals,
                env_api_key: settings.openai_api_key.clone(),
            },
            redactor: Arc::clone(&state.redactor),
            destinations: Destinations::from(state.as_ref()),
            credentials: Arc::clone(&state.shared.credentials),
            timeout: sections.routing_timeouts.global.seconds,
            next_id: state.executor.next_id,
        }
    }

    fn local_log(
        &self,
        route_type: FileRoute,
        args: &RequestMap,
    ) -> Result<Mutex<LoggingState>, GenericError> {
        let call_id = text(args, "litellm_call_id")
            .map_or_else(|| (self.next_id)().to_string(), str::to_owned);
        let model = text(args, "model").unwrap_or_default();
        let log = logging_state(
            &self.redactor,
            <&str>::from(route_type),
            model,
            &call_id,
            args,
        )
        .map_err(|error| plain_error(&error.to_string()))?;
        Ok(Mutex::new(log))
    }

    pub async fn call(
        &self,
        route_type: FileRoute,
        args: &RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<Json, GenericError> {
        if let Some(hint) = self.destinations.resolve(args)?
            && let Some(key) = hint.key
        {
            let mut resolved = args.clone();
            resolved.insert(
                "api_key".to_owned(),
                Json::Text(key.expose_secret().to_owned()),
            );
            return self.invoke(route_type, &resolved, logging).await;
        }
        self.invoke(route_type, args, logging).await
    }

    pub(super) async fn invoke(
        &self,
        route_type: FileRoute,
        args: &RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<Json, GenericError> {
        let input = arguments::parse(route_type, args, &self.credentials)?;
        let registry = self.registry();
        let local;
        let state = if let Some(handle) = logging {
            handle.state.as_ref()
        } else {
            local = self.local_log(route_type, args)?;
            &local
        };
        let failure = OnceCell::new();
        let source = Source {
            pool: &self.clients,
            failure: &failure,
        };
        let call = Invocation {
            calls: self,
            args: &input,
            source: &source,
            registry: &registry,
            log: SharedLog {
                state,
                redactor: &self.redactor,
            },
        };
        let result = call.run(route_type).await;
        if let Some(error) = failure.get() {
            return Err(GenericError::from(plain_error(&error.to_string())));
        }
        result
    }

    fn registry(&self) -> VectorStoreRegistry {
        let mut registry = self
            .destinations
            .stores
            .store_snapshot()
            .unwrap_or_default();
        registry.credentials = Arc::new(StoreCredentials {
            live: Arc::clone(&self.credentials),
            fallback: registry.credentials,
        });
        registry
    }
}

struct StoreCredentials {
    live: Arc<CredentialRegistry>,
    fallback: Arc<dyn VectorStoreCredentials>,
}

impl VectorStoreCredentials for StoreCredentials {
    fn credential_values(&self, name: &str) -> RequestMap {
        selected_credential(&self.live, name)
            .unwrap_or_else(|| self.fallback.credential_values(name))
    }
}

fn selected_credential(registry: &CredentialRegistry, name: &str) -> Option<RequestMap> {
    let item = registry.find_credential(name)?;
    let fields = item
        .credential_values
        .0
        .into_iter()
        .map(|(key, value)| (key, decision_from(&value.expose_json())));
    Some(fields.collect())
}

pub(super) fn text<'args>(args: &'args RequestMap, key: &str) -> Option<&'args str> {
    if let Some(Json::Text(value)) = args.get(key) {
        Some(value)
    } else {
        None
    }
}

struct Invocation<'call> {
    calls: &'call VectorFileCalls,
    args: &'call Arguments,
    source: &'call Source<'call>,
    registry: &'call VectorStoreRegistry,
    log: SharedLog<'call>,
}

impl Invocation<'_> {
    async fn run(&self, route: FileRoute) -> Result<Json, GenericError> {
        let fields = &self.args.fields;
        let input: Item = match route {
            FileRoute::Create => return Collection::Create(bind(fields)?).run(self).await,
            FileRoute::List => return Collection::List(bind(fields)?).run(self).await,
            FileRoute::Update => return Change::Update(bind(fields)?).apply(self).await,
            FileRoute::Delete => return Change::Delete(bind(fields)?).apply(self).await,
            FileRoute::Retrieve | FileRoute::Content => bind(fields)?,
        };
        let deps = SdkDeps {
            configs: &self.calls.configs,
            registry: Some(self.registry),
            request_timeout_seconds: self.calls.timeout,
            source: self.source,
            supplied: None,
        };
        let call = ReadCall {
            vector_store_id: &self.args.vector_store_id,
            file_id: &input.file_id,
            extra_headers: self.args.extra_headers.as_ref(),
            timeout: self.args.timeout,
            custom_llm_provider: self.args.custom_llm_provider.as_deref(),
            kwargs: &input.kwargs,
        };
        let mut session = ReadSession {
            call: &call,
            deps: &deps,
            log: self.log,
        };
        let result = if route == FileRoute::Content {
            session.aretrieve_content().await
        } else {
            session.aretrieve().await
        };
        result.map_err(|error| failure::read(&error, self.log.redactor))
    }
}
