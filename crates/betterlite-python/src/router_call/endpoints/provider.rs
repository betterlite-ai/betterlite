mod batches;
mod error;
pub(super) mod fields;
mod files;
mod media;
pub(super) mod relay;
mod resources;
mod vector;
mod video;
use self::Input::{Generate, Moderate};
use self::error::{EndpointError, internal};
use self::resources::Resources;
use crate::responses::session::SessionState;
use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::dispatch::{
    Dispatch, NoRules, image_generation, log::TracingCallLog, moderation,
};
use betterlite_core::operation::{
    image_generation::ImageGenerationRequest, moderation::ModerationRequest,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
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
use std::{collections::BTreeMap, sync::Arc, time::SystemTime};
enum Input {
    Generate,
    Moderate,
}
struct Provider {
    calls: Arc<Calls>,
    resources: Resources,
    api_base: RuntimeApiBase,
}
struct Calls(Arc<SessionState>, Arc<dyn WrapperClock>);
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
) -> Result<Registry, GenericError> {
    let settings = serde_json::to_string(&BTreeMap::from([("environment", &env)]))
        .map_err(EndpointError::Invalid)?;
    let mut session = SessionState::build(&settings, tools).map_err(internal)?;
    session.client = client.clone();
    session.executor.client = client.clone();
    let state = Arc::new(session);
    let calls = Calls(Arc::clone(&state), Arc::clone(&clock));
    let resources = Resources::build(&settings, &state)?;
    let executor: Executor = Arc::new(Provider {
        calls: Arc::new(calls),
        resources,
        api_base: RuntimeApiBase::bundled(),
    });
    let mut entries = relay::routes(client, clock, env)?;
    let mut videos = video::routes(&state);
    videos.extend(resources::containers(&state)?);
    for (name, adapter) in &videos {
        if let Some(blocking) = name.strip_prefix('a') {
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
        let mut metadata = RouteMetadata::from_args(&args);
        if let Some(Json::Text(model)) = args.get("model")
            && let Some(base) = self.api_base.api_base(model, &args)
        {
            metadata.base = Json::Text(base);
        }
        let mut outcome = match request.call_type.as_str() {
            "vector_store_search" | "avector_store_search" => {
                return vector::call(&self.calls.0, convert(&args)?, args, false).await;
            }
            "vector_store_create" | "avector_store_create" => {
                return vector::call(&self.calls.0, convert(&args)?, args, true).await;
            }
            "image_generation" | "aimage_generation" => {
                GenericOutcome::Json(self.media(convert(&args)?, Generate, args).await?)
            }
            "embedding" | "aembedding" => {
                self.resources
                    .embedding(&request.call_type, args, self.calls.0.drop_params)
                    .await?
            }
            "moderation" => {
                GenericOutcome::Json(self.media(convert(&args)?, Moderate, args).await?)
            }
            name => self.resources.invoke(name, args, &self.calls.0).await?,
        };
        metadata.stamp(&mut outcome);
        Ok(outcome)
    }
}
impl Provider {
    async fn media(
        &self,
        target: Target,
        kind: Input,
        mut args: RequestMap,
    ) -> Result<Json, GenericError> {
        let calls = &self.calls;
        let deployment = target.resolve(&calls.0)?;
        let model_id = deployment.model_id.clone();
        let model = deployment.litellm_model.clone();
        let dispatch = Arc::new(Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        let context = calls.context();
        let call_id = context.view().state.id.to_string();
        let failure = |error| error::dispatch(error, &model, &calls.0.redactor);
        match kind {
            Generate => {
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
            Moderate => {
                let request = ModerationRequest {
                    dispatch,
                    model_id,
                    call_id,
                    request: convert(&media::moderation_body(args)?)?,
                    calls: Arc::<Calls>::clone(calls),
                };
                let send = moderation::execute(request, &context);
                convert(&send.await.map_err(failure)?.response)
            }
        }
    }
}
impl Calls {
    fn context(&self) -> CallContext<'static> {
        CallContext::start(CallInputs {
            now: || SystemTime::from(self.1.now()),
            id: self.0.executor.next_id,
            privacy: false,
            deadline: None,
        })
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
    fn from_args(args: &RequestMap) -> Self {
        let id = if let Some(Json::Object(info)) = args.get("model_info") {
            info.get("id").cloned().unwrap_or(Json::Null)
        } else {
            Json::Null
        };
        let base = args.get("api_base").cloned().unwrap_or(Json::Null);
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
