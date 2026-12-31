mod arguments;
mod collection;
mod failure;
mod provider;
mod tests;
mod write;

use std::sync::{Arc, Mutex};

use betterlite_core::api::vector_file_read::service::configs::FileConfigs;
use betterlite_core::api::vector_file_read::service::{ReadCall, ReadSession, SdkDeps};
use betterlite_core::api::vector_store_registry::error::VectorStoreRegistryError;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_http::tls::TlsError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use strum::{EnumString, IntoStaticStr, VariantArray};
use uuid::Uuid;

use self::arguments::{Arguments, Collection, Item, bind};
use self::provider::{Clients, SharedLog};
use self::write::Change;
use crate::api::vector_search_routes::registry::{ConfigCredentials, load_registry};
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
    clients: Result<Clients, TlsError>,
    configs: FileConfigs,
    redactor: Arc<Redactor>,
    registry: Result<(VectorStoreRegistry, Arc<ConfigCredentials>), VectorStoreRegistryError>,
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
            registry: load_registry(state),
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
        let (registry, credentials) = self
            .registry
            .as_ref()
            .map_err(|error| plain_error(&error.to_string()))?;
        let source = self
            .clients
            .as_ref()
            .map_err(|error| plain_error(&error.to_string()))?;
        let input = arguments::parse(args, credentials)?;
        let local;
        let state = if let Some(handle) = logging {
            handle.state.as_ref()
        } else {
            local = self.local_log(route_type, args)?;
            &local
        };
        let call = Invocation {
            calls: self,
            args: &input,
            source,
            registry,
            log: SharedLog {
                state,
                redactor: &self.redactor,
            },
        };
        call.run(route_type).await
    }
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
    source: &'call Clients,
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
