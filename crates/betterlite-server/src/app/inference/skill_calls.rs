mod binding;
pub mod error;
pub(crate) mod executors;
pub mod pipeline;
mod tests;
use self::binding::{CreateArguments, ListArguments, SkillArguments, bind};
use self::error::SkillCallError;
use self::pipeline::SkillOperation;
use crate::proxy_logging::adapters::skills::repository::OwnedSkillRepository;
use crate::server::chat_setup::vertex_embedding::media_clock;
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::skills::create::call::{CreateSkillCall, SkillCreation};
use betterlite_core::api::skills::create::service::CreateSkillService;
use betterlite_core::api::skills::get_delete::call::{
    LITELLM_PROXY_PROVIDER, SkillCall, SkillRequest,
};
use betterlite_core::api::skills::get_delete::handler::SkillResponseHeaders;
use betterlite_core::api::skills::get_delete::hosted::HostedSkillsHandlers;
use betterlite_core::api::skills::get_delete::service::SkillsService;
use betterlite_core::api::skills::list::call::{ListSkillsCall, SkillListing};
use betterlite_core::api::skills::list::service::ListSkillsService;
use betterlite_core::api::skills::transport::create::CreateTransport;
use betterlite_core::api::skills::transport::{HttpSkills, SkillFileSource as _};
use betterlite_core::skills::operations::HostedSkillOps;
use betterlite_core::skills::operations::hosted::HostedSkillHandler;
use betterlite_core::skills::store::HostedSkillStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_sdk::call_files::skill_files::SkillFiles;
use indexmap::IndexMap;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
pub type SkillArgs = IndexMap<String, Json>;
pub type Blobs = Vec<Vec<u8>>;
pub type SkillLog<'log> = &'log mut LoggingState;
pub type SkillResult = Result<Json, SkillCallError>;
pub type SkillOutcome = Result<Json, SkillFailure>;
// the provider's response headers sit beside the error so a Set-Cookie value stays out of SkillCallError's derived Debug
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct SkillFailure {
    #[source]
    pub error: SkillCallError,
    pub headers: SkillResponseHeaders,
}
impl From<SkillCallError> for SkillFailure {
    fn from(error: SkillCallError) -> Self {
        Self {
            error,
            headers: SkillResponseHeaders::default(),
        }
    }
}
type Hosted = HostedSkillsHandlers<HostedSkillHandler<OwnedSkillRepository>>;
macro_rules! invoke {
    ($calls:ident, $kind:ident, $http:expr, $method:ident, $request:ident) => {{
        let service = $kind {
            http: $http,
            hosted: $calls.hosted()?,
            anthropic: &$calls.anthropic,
            core: &$calls.core,
            redactor: &$calls.executor.redactor,
        };
        let answer = service
            .$method($request)
            .await
            .map_err(|failure| SkillFailure {
                error: SkillCallError::from_class(failure.class),
                headers: failure.response_headers,
            })?;
        to_json(&answer).map_err(SkillFailure::from)
    }};
}
macro_rules! skill_action {
    ($name:ident, $operation:ident) => {
        async fn $name(&self, args: SkillArgs, log: SkillLog<'_>) -> SkillOutcome {
            let bound: SkillArguments = bind(args)?;
            let skill_id = bound
                .skill_id
                .ok_or_else(|| SkillCallError::field(bound.params.provider(), "skill_id"))?;
            let call = SkillCall {
                skill_id: &skill_id,
                params: bound.params,
                kwargs: &bound.kwargs,
                litellm_call_id: bound.litellm_call_id.as_deref(),
            };
            let request = SkillRequest {
                call: &call,
                logging: log,
            };
            invoke!(self, SkillsService, &self.http, $operation, request)
        }
    };
}
pub struct SkillCalls {
    client: ProxiedClient,
    http: HttpSkills,
    anthropic: AnthropicSettings,
    core: CoreSettings,
    executor: Arc<ChatExecutor>,
    hosted: Option<Hosted>,
}
impl SkillCalls {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let core = CoreSettings {
            request_timeout_seconds: config.sections.routing_timeouts.global.seconds,
            request_timeout_explicit: config.sections.routing_timeouts.global.explicitly_set,
            litellm_request_timeout: config.litellm_settings.request_timeout,
            model_timeout_overrides: config
                .model_list
                .iter()
                .map(|model| model.litellm_params.timeout)
                .collect(),
        };
        let hosted = HostedSkillStore::new(
            OwnedSkillRepository::new(routed_stores(state)),
            Arc::new(|| Uuid::new_v4().to_string()),
            media_clock(),
        )
        .ok()
        .map(|store| {
            let handler = Arc::new(HostedSkillHandler {
                ops: HostedSkillOps { store },
            });
            HostedSkillsHandlers {
                create: Box::new(move || Arc::clone(&handler)),
                cached: Mutex::new(None),
            }
        });
        Self {
            http: HttpSkills::new(state.shared.client.clone()),
            client: state.shared.client.clone(),
            anthropic: AnthropicSettings::from(&config.sections.anthropic_credentials),
            core,
            executor: Arc::clone(&state.executor),
            hosted,
        }
    }
    fn hosted(&self) -> Result<&Hosted, SkillCallError> {
        self.hosted.as_ref().ok_or_else(|| {
            SkillCallError::internal("the hosted skills store could not be built".to_owned())
        })
    }
    // the call the router and the direct branch make, so a failure keeps the provider's headers
    pub async fn call(
        &self,
        operation: SkillOperation,
        args: SkillArgs,
        log: SkillLog<'_>,
        blobs: Blobs,
    ) -> SkillOutcome {
        match operation {
            SkillOperation::Create => self.created(args, log, blobs).await,
            SkillOperation::List => self.listed(args, log).await,
            SkillOperation::Get => self.fetched(args, log).await,
            SkillOperation::Delete => self.removed(args, log).await,
        }
    }
    // litellm's four skill functions raise the error alone
    pub async fn create(&self, args: SkillArgs, log: SkillLog<'_>, blobs: Blobs) -> SkillResult {
        self.created(args, log, blobs)
            .await
            .map_err(|failure| failure.error)
    }
    pub async fn list(&self, args: SkillArgs, log: SkillLog<'_>) -> SkillResult {
        self.listed(args, log)
            .await
            .map_err(|failure| failure.error)
    }
    pub async fn get(&self, args: SkillArgs, log: SkillLog<'_>) -> SkillResult {
        self.fetched(args, log)
            .await
            .map_err(|failure| failure.error)
    }
    pub async fn delete(&self, args: SkillArgs, log: SkillLog<'_>) -> SkillResult {
        self.removed(args, log)
            .await
            .map_err(|failure| failure.error)
    }
    async fn created(&self, args: SkillArgs, log: SkillLog<'_>, blobs: Blobs) -> SkillOutcome {
        let bound: CreateArguments = bind(args)?;
        let source = SkillFiles::new(blobs);
        let hosted = bound
            .files
            .as_deref()
            .filter(|_| bound.params.provider() == LITELLM_PROXY_PROVIDER)
            .map(|files| hosted_files(&source, files))
            .transpose()?;
        let call = CreateSkillCall {
            params: bound.params,
            display_title: bound.display_title.as_deref(),
            files: hosted.as_deref().or(bound.files.as_deref()),
            extra_body: bound.extra_body.as_ref(),
            kwargs: &bound.kwargs,
            litellm_call_id: bound.litellm_call_id.as_deref(),
        };
        let transport = CreateTransport::new(self.client.clone(), Box::new(source));
        let request = SkillCreation {
            call: &call,
            logging: log,
        };
        invoke!(self, CreateSkillService, &transport, create_skill, request)
    }
    async fn listed(&self, args: SkillArgs, log: SkillLog<'_>) -> SkillOutcome {
        let ListArguments {
            params,
            limit,
            page,
            source,
            after_id,
            before_id,
            kwargs,
            litellm_call_id,
            ..
        } = bind(args)?;
        // LiteLLM accepts after_id and before_id but ignores them on both list paths
        drop((after_id, before_id));
        let listing = SkillListing {
            logging: log,
            call: &ListSkillsCall {
                kwargs: &kwargs,
                litellm_call_id: litellm_call_id.as_deref(),
                params,
                limit,
                source: source.as_deref(),
                page: page.as_deref(),
            },
        };
        invoke!(self, ListSkillsService, &self.http, list_skills, listing)
    }
    skill_action!(fetched, get_skill);
    skill_action!(removed, delete_skill);
}
fn hosted_files(source: &SkillFiles, items: &[Json]) -> Result<Vec<Json>, SkillCallError> {
    let files = source
        .resolve(LITELLM_PROXY_PROVIDER, items)
        .map_err(|_error| SkillCallError::field(LITELLM_PROXY_PROVIDER, "files"))?;
    Ok(files
        .into_iter()
        .map(|file| {
            let encoded = STANDARD.encode(file.bytes);
            let mut tuple = vec![Json::Text(file.name), Json::Text(encoded)];
            tuple.extend(file.content_type.map(Json::Text));
            Json::List(tuple)
        })
        .collect())
}
fn to_json<T>(value: &T) -> SkillResult
where
    T: Serialize,
{
    let text = serde_json::to_string(value)
        .map_err(|error| SkillCallError::internal(error.to_string()))?;
    serde_json::from_str(&text).map_err(|error| SkillCallError::internal(error.to_string()))
}
