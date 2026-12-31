mod arguments;
mod failure;
mod provider;
mod tests;

use std::sync::{Arc, Mutex};

use betterlite_core::api::vector_file_create::{
    CreateFileRequest, ListFileRequest, VectorFileCreateDeps, VectorFileCreates,
};
use betterlite_core::api::vector_file_read::service::configs::FileConfigs;
use betterlite_core::api::vector_file_read::service::{ReadCall, ReadSession, SdkDeps};
use betterlite_core::api::vector_file_write::{
    FileUpdateRequest, FileWriteRequest, VectorFileWriteDeps, VectorFileWrites,
};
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

use self::arguments::{Arguments, Collection, Item, Update, bind};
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
        let input = arguments::parse(args, credentials)?;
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
        let deps = VectorFileCreateDeps {
            logging: state,
            registry: Some(registry),
            redactor: &self.redactor,
            request_timeout_seconds: self.timeout,
        };
        let call = Invocation { provider, deps };
        call.run(route_type, &input).await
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
    deps: VectorFileCreateDeps<'call>,
}

enum Change {
    Update(Update),
    Delete(Item),
}

impl Invocation<'_> {
    async fn run(&self, route: FileRoute, args: &Arguments) -> Result<Json, GenericError> {
        let fields = &args.fields;
        match route {
            FileRoute::Create => {
                self.collection(args, Collection::Create(bind(fields)?))
                    .await
            }
            FileRoute::List => self.collection(args, Collection::List(bind(fields)?)).await,
            FileRoute::Retrieve | FileRoute::Content => self.read(args, route).await,
            FileRoute::Update => self.write(args, Change::Update(bind(fields)?)).await,
            FileRoute::Delete => self.write(args, Change::Delete(bind(fields)?)).await,
        }
    }

    async fn collection(
        &self,
        args: &Arguments,
        operation: Collection,
    ) -> Result<Json, GenericError> {
        let sdk = VectorFileCreates {
            service: &self.provider,
            deps: self.deps,
        };
        let transport = operation.transport(args);
        let result = match &operation {
            Collection::Create(input) => {
                let request = CreateFileRequest {
                    transport,
                    file_id: &input.file_id,
                    attributes: input.attributes.as_ref(),
                    chunking_strategy: input.chunking_strategy.as_ref(),
                };
                sdk.acreate(&request).await
            }
            Collection::List(input) => {
                let request = ListFileRequest {
                    transport,
                    after: input.after.as_deref(),
                    before: input.before.as_deref(),
                    filter: input.filter.as_deref(),
                    limit: input.limit,
                    order: input.order.as_deref(),
                };
                sdk.alist(&request).await
            }
        };
        result.map_err(|error| {
            failure::create(*error, self.provider.failure.get(), self.deps.redactor)
        })
    }

    async fn read(&self, args: &Arguments, route: FileRoute) -> Result<Json, GenericError> {
        let input: Item = bind(&args.fields)?;
        let deps = SdkDeps {
            configs: &self.provider.calls.configs,
            registry: self.deps.registry,
            request_timeout_seconds: self.deps.request_timeout_seconds,
            source: self.provider.source,
            supplied: None,
        };
        let call = ReadCall {
            vector_store_id: &args.vector_store_id,
            file_id: &input.file_id,
            extra_headers: args.extra_headers.as_ref(),
            timeout: args.timeout,
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            kwargs: &input.kwargs,
        };
        let mut session = ReadSession {
            call: &call,
            deps: &deps,
            log: SharedLog {
                state: self.deps.logging,
                redactor: self.deps.redactor,
            },
        };
        let result = if route == FileRoute::Content {
            session.aretrieve_content().await
        } else {
            session.aretrieve().await
        };
        result.map_err(|error| failure::read(&error, self.deps.redactor))
    }

    async fn write(&self, args: &Arguments, change: Change) -> Result<Json, GenericError> {
        let writes = VectorFileWrites {
            service: &self.provider,
            deps: VectorFileWriteDeps {
                logging: self.deps.logging,
                redactor: self.deps.redactor,
                registry: self.deps.registry,
                request_timeout_seconds: self.deps.request_timeout_seconds,
            },
        };
        let (Change::Update(Update {
            file_id, kwargs, ..
        })
        | Change::Delete(Item { file_id, kwargs })) = &change;
        let write = FileWriteRequest {
            vector_store_id: &args.vector_store_id,
            file_id,
            extra_headers: args.extra_headers.as_ref(),
            timeout: args.timeout,
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            kwargs,
        };
        let result = match &change {
            Change::Update(update) => {
                writes
                    .aupdate(&FileUpdateRequest {
                        write,
                        attributes: Some(&update.attributes),
                        extra_body: update.extra_body.as_ref(),
                    })
                    .await
            }
            Change::Delete(_) => writes.adelete(&write).await,
        };
        result.map_err(|error| failure::write(error, self.deps.redactor))
    }
}
