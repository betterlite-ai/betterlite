mod arguments;
pub mod catalog;
mod collection;
pub(crate) mod destination;
pub mod failure;
mod provider;
mod tests;
mod write;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::parameters::CREDENTIAL_FIELDS;
use betterlite_config::credentials::CredentialItem;
use betterlite_core::api::vector_file_provider::{
    CredentialLookup, CredentialLookupError, OperationKwargs,
};
use betterlite_core::api::vector_file_read::service::configs::FileConfigs;
use betterlite_core::api::vector_file_read::service::{ReadCall, ReadSession, SdkDeps};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use betterlite_redact::setting_redaction::is_secret_setting;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::fields::field;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use opentelemetry::Context;
use secrecy::SecretString;
use strum::{EnumString, IntoStaticStr, VariantArray};
use tokio::sync::OnceCell;
use uuid::Uuid;

use self::arguments::{Arguments, Collection, Item, bind};
use self::catalog::ModelHint;
use self::provider::{Clients, SharedLog, Source};
use self::write::Change;
use crate::credentials::registry::CredentialRegistry;
use crate::state::ServerState;
use crate::state::request_setup::snapshot;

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
    stores: Arc<VectorStores>,
    credentials: Arc<CredentialRegistry>,
    timeout: f64,
    next_id: fn() -> Uuid,
}

pub(super) struct CheckedDestination(pub(super) Option<ModelHint>);

impl VectorFileCalls {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Self {
        let sections = &state.config.sections;
        let settings = &sections.resource_sdk_settings;
        let openai_org = settings.openai_organization.as_ref();
        let globals = LiteLlmGlobals {
            organization: settings.organization.as_ref().or(openai_org).cloned(),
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
            stores: Arc::clone(&state.shared.vector_stores),
            credentials: Arc::clone(&state.shared.credentials),
            timeout: sections.routing_timeouts.global.seconds,
            next_id: state.executor.next_id,
        }
    }

    fn new_log(&self, route: &str, args: &RequestMap) -> Result<Mutex<LoggingState>, GenericError> {
        let call_id = text(args, "litellm_call_id")
            .map_or_else(|| (self.next_id)().to_string(), str::to_owned);
        let model = text(args, "model").unwrap_or_default();
        let mut public = args.clone();
        public.retain(|name, value| public_argument(name, value));
        logging_state(&self.redactor, route, model, &call_id, &public)
            .map(Mutex::new)
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))
    }

    fn arguments(&self, route: FileRoute, args: &RequestMap) -> Result<Arguments, GenericError> {
        let context = Context::current();
        if let Some(checked) = context.get::<CheckedDestination>() {
            return arguments::parse(route, args, &self.credentials, checked.0.as_ref());
        }
        let hint = destination::resolve(route, args)?;
        arguments::parse(route, args, &self.credentials, hint.as_ref())
    }

    pub async fn call(
        &self,
        route_type: FileRoute,
        args: &RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<Json, GenericError> {
        let mut input = self.arguments(route_type, args)?;
        let registry = self.registry(&mut input)?;
        let local;
        let state = if let Some(handle) = logging {
            handle.state.as_ref()
        } else {
            local = self.new_log(<&str>::from(route_type), args)?;
            &local
        };
        let failure = OnceCell::new();
        let source = Source {
            pool: &self.clients,
            failure: &failure,
        };
        let call = Invocation {
            configs: self.configs.with_key(input.api_key.take()),
            timeout: self.timeout,
            args: &input,
            source: &source,
            registry,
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

    fn registry(&self, args: &mut Arguments) -> Result<RequestMap, GenericError> {
        let stores = &self.stores.stores;
        let live = stores.read().unwrap_or_else(PoisonError::into_inner);
        let Some(registry) = live.as_ref() else {
            return Ok(RequestMap::new());
        };
        let Some(name) = registry
            .stores
            .iter()
            .filter(|store| store.vector_store_id.as_ref() == Some(&args.vector_store_id))
            .filter_map(|store| store.litellm_credential_name.as_deref())
            .find(|name| !name.is_empty())
        else {
            return Ok(RequestMap::new());
        };
        let mut fields = selected_credential(&self.credentials, name).map_or_else(
            || registry.credentials.credential_values(name),
            |item| snapshot(&[item]).values(name),
        );
        if fields.contains_key("api_key") {
            args.api_key = field::<String>(&fields, "api_key")
                .map_err(|error| arguments::bad_request(error.to_string()))?
                .map(SecretString::from);
        }
        fields.retain(|key, value| public_argument(key, value));
        Ok(fields)
    }
}

fn selected_credential(registry: &CredentialRegistry, name: &str) -> Option<CredentialItem> {
    let mut item = registry.find_credential(name)?;
    // Only the OpenAI key has a provider binding. Leave other secrets in the typed registry.
    let values = &mut item.credential_values.0;
    values.retain(|param, _| param == "api_key" || !secret_field(param));
    Some(item)
}

fn secret_field(name: &str) -> bool {
    let field = name
        .strip_prefix("user_api_key_")
        .or_else(|| name.strip_prefix("default_api_key_"))
        .unwrap_or(name);
    is_secret_setting(field) || field.to_ascii_lowercase().contains("apikey")
}

pub(crate) fn public_argument(name: &str, value: &mut Json) -> bool {
    let extension = matches!(value, Json::Object(_))
        && !CREDENTIAL_FIELDS.contains(&name)
        && name
            .strip_suffix("_key")
            .is_some_and(|prefix| !secret_field(prefix));
    if name == catalog::SELECTION
        || (name != "litellm_credential_name" && !extension && secret_field(name))
    {
        return false;
    }
    let mut pending = vec![value];
    while let Some(node) = pending.pop() {
        match node {
            Json::Object(fields) => {
                fields.retain(|key, _| !secret_field(key));
                pending.extend(fields.values_mut());
            }
            Json::List(items) => pending.extend(items),
            Json::Null | Json::Text(_) | Json::Number(_) | Json::Bool(_) => {}
        }
    }
    true
}

struct Invocation<'call> {
    configs: FileConfigs,
    timeout: f64,
    args: &'call Arguments,
    source: &'call Source<'call>,
    registry: RequestMap,
    log: SharedLog<'call>,
}

impl CredentialLookup for Invocation<'_> {
    fn lookup_credentials(&self, _id: &str) -> Result<OperationKwargs, CredentialLookupError> {
        Ok(OperationKwargs(self.registry.clone()))
    }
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
            configs: &self.configs,
            registry: Some(self),
            request_timeout_seconds: self.timeout,
            source: self.source,
            supplied: None,
        };
        let call = ReadCall {
            vector_store_id: &self.args.vector_store_id,
            file_id: &input.file_id,
            extra_headers: self.args.extra_headers.as_ref(),
            timeout: self.args.timeout,
            custom_llm_provider: self.args.custom_llm_provider.as_deref(),
            kwargs: &input.kwargs.0,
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
