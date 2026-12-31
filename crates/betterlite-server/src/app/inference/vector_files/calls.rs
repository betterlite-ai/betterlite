mod arguments;
mod failure;
mod provider;
mod tests;

use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_file_create::{VectorFileCreateDeps, VectorFileCreates};
use betterlite_core::api::vector_file_read::service::configs::FileConfigs;
use betterlite_core::api::vector_file_read::service::{ReadSession, SdkDeps};
use betterlite_core::api::vector_file_write::{VectorFileWriteDeps, VectorFileWrites};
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
use tokio::sync::OnceCell;
use uuid::Uuid;

use self::arguments::{Create, Item, List, Update, bind};
use self::provider::{Clients, Provider, SharedLog};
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
        let fields = arguments::fields(args, credentials)?;
        let local;
        let state = if let Some(handle) = logging {
            handle.state.as_ref()
        } else {
            local = self.local_log(route_type, args)?;
            &local
        };
        let provider = Provider {
            calls: self,
            source,
            failure: OnceCell::new(),
        };
        let call = Invocation {
            provider,
            registry,
            logging: state,
        };
        call.run(route_type, fields).await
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
    provider: Provider<'call>,
    registry: &'call VectorStoreRegistry,
    logging: &'call Mutex<LoggingState>,
}

impl Invocation<'_> {
    async fn run(&self, route: FileRoute, fields: JsonValue) -> Result<Json, GenericError> {
        let calls = self.provider.calls;
        match route {
            FileRoute::Create => {
                self.creates()
                    .acreate(&bind::<Create>(fields)?.request())
                    .await
            }
            FileRoute::List => self.creates().alist(&bind::<List>(fields)?.request()).await,
            FileRoute::Retrieve | FileRoute::Content => {
                return self.read(&bind(fields)?, route).await;
            }
            FileRoute::Update => {
                return self
                    .writes()
                    .aupdate(&bind::<Update>(fields)?.request())
                    .await
                    .map_err(|error| failure::write(error, &calls.redactor));
            }
            FileRoute::Delete => {
                return self
                    .writes()
                    .adelete(&bind::<Item>(fields)?.delete())
                    .await
                    .map_err(|error| failure::write(error, &calls.redactor));
            }
        }
        .map_err(|error| failure::create(*error, self.provider.failure.get(), &calls.redactor))
    }

    fn creates(&self) -> VectorFileCreates<'_, Provider<'_>> {
        let calls = self.provider.calls;
        VectorFileCreates {
            service: &self.provider,
            deps: VectorFileCreateDeps {
                logging: self.logging,
                redactor: &calls.redactor,
                registry: Some(self.registry),
                request_timeout_seconds: calls.timeout,
            },
        }
    }

    async fn read(&self, args: &Item, route: FileRoute) -> Result<Json, GenericError> {
        let calls = self.provider.calls;
        let deps = SdkDeps {
            configs: &calls.configs,
            registry: Some(self.registry),
            request_timeout_seconds: calls.timeout,
            source: self.provider.source,
            supplied: None,
        };
        let mut session = ReadSession {
            call: &args.read(),
            deps: &deps,
            log: SharedLog {
                state: self.logging,
                redactor: &calls.redactor,
            },
        };
        let result = if route == FileRoute::Content {
            session.aretrieve_content().await
        } else {
            session.aretrieve().await
        };
        result.map_err(|error| failure::read(&error, &calls.redactor))
    }

    fn writes(&self) -> VectorFileWrites<'_, Provider<'_>> {
        let calls = self.provider.calls;
        VectorFileWrites {
            service: &self.provider,
            deps: VectorFileWriteDeps {
                logging: self.logging,
                redactor: &calls.redactor,
                registry: Some(self.registry),
                request_timeout_seconds: calls.timeout,
            },
        }
    }
}
