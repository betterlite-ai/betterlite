mod batches;
pub(super) mod error;
pub(super) mod fields;
mod files;
pub(super) mod media;
pub(in crate::router_call) mod relay;
mod resources;
mod response_usage;
pub(super) mod text_options;
pub(super) mod text_reply;
pub(in crate::router_call) mod text_stream;
mod vector;
mod video;
use self::error::{EndpointError, internal};
use self::media::{Exchange, SdkExchange};
use self::resources::Resources;
use crate::cost::settings::SettingsWire;
use crate::responses::session::SessionState;
use crate::router_call::native::video_usage::List;
use async_trait::async_trait;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::sections::openai_credentials;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::dispatch::{Dispatch, NoRules, image_generation, log::TracingCallLog};
use betterlite_core::operation::image_generation::ImageGenerationRequest;
use betterlite_http::proxy::{
    ProxiedClient, UpstreamResponse, outbound::OutboundRequest, transport_error::TransportError,
};
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::workload_identity::{
    auth::WorkloadIdentityAuth,
    config::{self as identity, SdkCapability, SdkWorkloadIdentity as Identity, resolve_config},
    error::WorkloadIdentityError as IdentityError,
    transport::WorkloadIdentityTransport,
};
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_completion::ports::ApiBaseLookup as _;
use secrecy::SecretString;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, sync::Arc, sync::Mutex, sync::PoisonError, time::SystemTime};
struct Provider {
    calls: Arc<Calls>,
    resources: Resources,
    api_base: Arc<RuntimeApiBase>,
}
type Auth<T> = WorkloadIdentityAuth<TokenExchange<T>>;
pub(super) struct TokenExchange<T>(Arc<SessionState>, Arc<T>);
impl<T: Exchange> WorkloadIdentityTransport for TokenExchange<T> {
    async fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        // Only a token refresh needs HTTPX to validate all the exchange proxy mounts.
        let policy = Arc::new(resolve_httpx(&self.0.environment));
        let client = ProxiedClient::outbound(&policy).map_err(TransportError::Rejected)?;
        Box::pin(self.1.dispatch(&client, request)).await
    }
}
pub(super) struct Calls<T = SdkExchange>(
    pub(super) Arc<SessionState>,
    pub(super) Arc<dyn WrapperClock>,
    pub(super) Arc<T>,
    pub(super) Mutex<Option<Arc<Auth<T>>>>,
);
type Resolved = Result<Option<Identity>, IdentityError>;
impl<T: Exchange> Calls<T> {
    pub(super) fn identity(&self, route: &ChatDeployment) -> Resolved {
        let environment = identity::WorkloadIdentityEnvironment {
            env_api_key: self.0.defaults.api_keys.first(),
            litellm_api_base: None,
            credentials: &openai_credentials::Settings::default(),
            identity: &self.0.openai_identity,
        };
        let base = Some(route.api_base.as_str());
        resolve_config(route.api_key.as_ref(), base, environment)?
            .map(|config| config.to_sdk_workload_identity(SdkCapability::AVAILABLE))
            .transpose()
    }
    pub(super) fn auth(&self, config: &Identity, rejected: Option<&Arc<Auth<T>>>) -> Arc<Auth<T>> {
        // Each session resolves a single identity. A late 401 must not evict another task's refresh.
        let mut slot = self.3.lock().unwrap_or_else(PoisonError::into_inner);
        slot.take_if(|auth| rejected.is_some_and(|old| Arc::ptr_eq(auth, old)));
        Arc::clone(slot.get_or_insert_with(|| {
            let clock = Arc::clone(&self.1);
            let timer = Arc::new(move || clock.monotonic());
            let exchange = TokenExchange(Arc::clone(&self.0), Arc::clone(&self.2));
            Arc::new(Auth::new(config.clone(), Arc::new(exchange), timer))
        }))
    }
}
pub(in crate::router_call) struct Registry {
    pub(in crate::router_call) entries: Vec<(String, Executor)>,
    pub(in crate::router_call) state: Arc<SessionState>,
}
#[derive(Deserialize)]
struct Target {
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    timeout: Option<f64>,
    organization: Option<String>,
}
pub(in crate::router_call) fn entries(
    client: &ProxiedClient,
    clock: Arc<dyn WrapperClock>,
    env: BTreeMap<String, String>,
    tools: Arc<DualLocalCache>,
    costs: SettingsWire,
) -> Result<Registry, GenericError> {
    let settings = serde_json::to_string(&BTreeMap::from([("environment", &env)]))
        .map_err(EndpointError::Invalid)?;
    let mut session = SessionState::build(&settings, tools).map_err(internal)?;
    session.client = client.clone();
    session.executor.client = client.clone();
    let state = Arc::new(session);
    let resources = Resources::build(&settings, &state, costs)?;
    let api_base = Arc::new(RuntimeApiBase::bundled());
    let exchange = Arc::new(SdkExchange);
    let timer = Arc::clone(&clock);
    let calls = Calls(Arc::clone(&state), timer, exchange, Mutex::default());
    let executor: Executor = Arc::new(Provider {
        calls: Arc::new(calls),
        resources,
        api_base: Arc::clone(&api_base),
    });
    let mut entries = relay::routes(client, clock, env, None)?;
    let mut videos = video::routes(&state);
    videos.extend(resources::containers(&state, &api_base)?);
    for (name, adapter) in &videos {
        if let Some(blocking) = name.strip_prefix('a') {
            if blocking == "video_list" {
                entries.push((blocking.to_owned(), Arc::new(List(Arc::clone(adapter)))));
                continue;
            }
            entries.push((blocking.to_owned(), Arc::clone(adapter)));
        }
    }
    entries.extend(videos);
    for name in resources::ENDPOINTS.split_whitespace() {
        entries.push((name.to_owned(), Arc::clone(&executor)));
    }
    Ok(Registry { entries, state })
}
pub(super) fn convert<T, S>(input: &S) -> Result<T, GenericError>
where
    T: DeserializeOwned,
    S: Serialize,
{
    serde_json::to_vec(input)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|source| GenericError::from(EndpointError::Invalid(source)))
}
impl Target {
    fn resolve(self, session: &SessionState) -> Result<ChatDeployment, GenericError> {
        let model = self
            .model
            .unwrap_or_else(|| String::from("openai/omni-moderation-latest"));
        let deployment = ModelDeployment {
            model_name: model.clone(),
            model_info: ModelInfo::default(),
            litellm_params: LiteLlmParams {
                model: Some(model),
                api_key: self.api_key,
                api_base: self.api_base,
                timeout: self.timeout,
                stream_timeout: None,
                ssl_verify: None,
                api_version: None,
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
        };
        let mut target = ChatDeployment::resolve(&deployment, &session.defaults)
            .map_err(EndpointError::Invalid)?;
        target.organization = self.organization.or(target.organization);
        Ok(target)
    }
}
#[async_trait]
impl GenericCallExecutor for Provider {
    async fn call(&self, request: GenericRequest) -> Answer {
        let mut args = request.args;
        args.retain(|_key, value| *value != Json::Null);
        args.shift_remove("client");
        args.shift_remove("_file_encoding");
        let metadata = RouteMetadata::from_args(&args, &self.api_base);
        let mut outcome = match request.call_type.as_str() {
            "vector_store_search" | "avector_store_search" => {
                return vector::call(&self.calls.0, convert(&args)?, args, false).await;
            }
            "vector_store_create" | "avector_store_create" => {
                return vector::call(&self.calls.0, convert(&args)?, args, true).await;
            }
            "image_generation" | "aimage_generation" => {
                GenericOutcome::Json(self.image(convert(&args)?, args).await?)
            }
            "embedding" | "aembedding" => {
                self.resources
                    .embedding(&request.call_type, args, &self.calls.0)
                    .await?
            }
            "moderation" => media::moderate(&self.calls, convert(&args)?, args).await?,
            name => self.resources.invoke(name, args, &self.calls.0).await?,
        };
        metadata.stamp(&mut outcome);
        Ok(outcome)
    }
}
impl Provider {
    async fn image(&self, target: Target, mut args: RequestMap) -> Result<Json, GenericError> {
        let calls = &self.calls;
        let deployment = target.resolve(&calls.0)?;
        let model_id = deployment.model_id.clone();
        let model = deployment.litellm_model.clone();
        let dispatch = Arc::new(Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        let context = CallContext::start(CallInputs {
            now: || SystemTime::from(calls.1.now()),
            id: calls.0.executor.next_id,
            privacy: false,
            deadline: None,
        });
        let call_id = context.view().state.id.to_string();
        let failure = |error| error::dispatch(error, &model, &calls.0.redactor);
        let request = ImageGenerationRequest {
            dispatch,
            model_id,
            call_id,
            calls: Arc::<Calls>::clone(calls),
            prompt: convert(&args.shift_remove("prompt"))?,
            optional_params: args,
        };
        let send = image_generation::execute(request, &context);
        Ok(send.await.map_err(failure)?.body)
    }
}
fn collect(fields: &mut RequestMap, names: &str) -> RequestMap {
    let mut params = RequestMap::new();
    for key in names.split_whitespace() {
        if let Some(value) = fields.shift_remove(key) {
            params.insert(key.to_owned(), value);
        }
    }
    params
}
struct RouteMetadata {
    base: Json,
    id: Json,
}
impl RouteMetadata {
    fn from_args(args: &RequestMap, lookup: &RuntimeApiBase) -> Self {
        let id = if let Some(Json::Object(info)) = args.get("model_info") {
            info.get("id").cloned().unwrap_or(Json::Null)
        } else {
            Json::Null
        };
        let resolved = args
            .get("model")
            .and_then(as_text)
            .and_then(|model| lookup.api_base(model, args));
        let base = resolved.map_or_else(
            || args.get("api_base").cloned().unwrap_or(Json::Null),
            Json::Text,
        );
        Self { base, id }
    }

    fn stamp(self, outcome: &mut GenericOutcome) {
        let GenericOutcome::Json(Json::Object(fields)) = outcome else {
            return;
        };
        let entry = fields
            .entry("_hidden_params".to_owned())
            .or_insert_with(|| Json::Object(RequestMap::new()));
        if let Json::Object(metadata) = entry {
            if matches!(metadata.get("api_base"), None | Some(Json::Null)) {
                metadata.insert("api_base".to_owned(), self.base);
            }
            metadata
                .entry("additional_headers".to_owned())
                .or_insert_with(|| Json::Object(RequestMap::new()));
            metadata.insert("model_id".to_owned(), self.id);
        }
    }
}
