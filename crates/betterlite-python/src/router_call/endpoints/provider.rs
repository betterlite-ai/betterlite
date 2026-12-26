mod batches;
mod error;
pub(super) mod fields;
mod files;
mod media;
pub(super) mod relay;
mod resources;
mod vector;
mod video;
use self::Input::{Embed, Generate, Moderate};
use self::error::{EndpointError, internal};
use self::resources::Resources;
use crate::responses::session::SessionState;
use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::dispatch::{
    Dispatch, NoRules, embedding, image_generation, log::TracingCallLog, moderation,
};
use betterlite_core::operation::{
    embedding::EmbeddingRequest, image_generation::ImageGenerationRequest,
    moderation::ModerationRequest,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use secrecy::SecretString;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, sync::Arc, time::SystemTime};
enum Input {
    Generate,
    Embed,
    Moderate,
}
struct Provider {
    calls: Arc<Calls>,
    resources: Resources,
}
struct Calls(Arc<SessionState>, Arc<dyn WrapperClock>);
pub(in crate::router_call) struct Registry {
    pub(in crate::router_call) entries: Vec<(String, Executor)>,
    pub(in crate::router_call) state: Arc<SessionState>,
}
struct Attempt {
    model_id: String,
    model: String,
    dispatch: Arc<Dispatch>,
    calls: Arc<Calls>,
    context: CallContext<'static>,
}
#[derive(Deserialize)]
struct Target {
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    timeout: Option<f64>,
    organization: Option<String>,
    model_info: Option<RequestMap>,
}
pub(in crate::router_call) fn entries(
    client: &ProxiedClient,
    clock: Arc<dyn WrapperClock>,
    env: BTreeMap<String, String>,
    tools: Arc<DualLocalCache>,
) -> Result<Registry, GenericError> {
    let settings = serde_json::to_string(&BTreeMap::from([("environment", &env)]))
        .map_err(EndpointError::from)?;
    let mut session = SessionState::build(&settings, tools).map_err(internal)?;
    session.client = client.clone();
    session.executor.client = client.clone();
    let state = Arc::new(session);
    let calls = Calls(Arc::clone(&state), Arc::clone(&clock));
    let resources = Resources::build(&settings, &state)?;
    let executor: Executor = Arc::new(Provider {
        calls: Arc::new(calls),
        resources,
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
        .map_err(|source| GenericError::from(EndpointError::Json(source)))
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
        let mut target =
            ChatDeployment::resolve(&deployment, &session.defaults).map_err(EndpointError::from)?;
        target.organization = self.organization.or(target.organization);
        Ok(target)
    }
    fn prepare(self, calls: &Arc<Calls>) -> Result<Attempt, GenericError> {
        let deployment = self.resolve(&calls.0)?;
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
        Ok(Attempt {
            model,
            model_id,
            dispatch,
            context,
            calls: Arc::clone(calls),
        })
    }
}
#[async_trait]
impl GenericCallExecutor for Provider {
    async fn call(&self, request: GenericRequest) -> Answer {
        let mut args = request.args;
        args.retain(|_key, value| *value != Json::Null);
        args.shift_remove("client");
        args.shift_remove("_file_encoding");
        let mut target: Target = convert(&args)?;
        let mut info = target.model_info.take().unwrap_or_default();
        let base = args.get("api_base").cloned().unwrap_or(Json::Null);
        let id = info.shift_remove("id").unwrap_or(Json::Null);
        let mut outcome = match request.call_type.as_str() {
            "vector_store_search" | "avector_store_search" => {
                return vector::call(&self.calls.0, target, args, false).await;
            }
            "vector_store_create" | "avector_store_create" => {
                return vector::call(&self.calls.0, target, args, true).await;
            }
            "image_generation" | "aimage_generation" => {
                GenericOutcome::Json(target.prepare(&self.calls)?.execute(Generate, args).await?)
            }
            "embedding" | "aembedding"
                if args.contains_key("extra_headers") || args.contains_key("headers") =>
            {
                self.resources.embedding(&request.call_type, args).await?
            }
            "embedding" | "aembedding" => {
                GenericOutcome::Json(target.prepare(&self.calls)?.execute(Embed, args).await?)
            }
            "moderation" => {
                GenericOutcome::Json(target.prepare(&self.calls)?.execute(Moderate, args).await?)
            }
            name => self.resources.invoke(name, args, &self.calls.0).await?,
        };
        if let GenericOutcome::Json(Json::Object(fields)) = &mut outcome {
            stamp_route(fields, base, id);
        }
        Ok(outcome)
    }
}
impl Attempt {
    async fn execute(self, kind: Input, args: RequestMap) -> Result<Json, GenericError> {
        let call_id = self.context.view().state.id.to_string();
        let state = Arc::clone(&self.calls.0);
        let failure = |error| error::dispatch(error, &self.model, &state.redactor);
        let (body, headers) = match kind {
            Generate => {
                let request =
                    image_request(self.model_id, call_id, self.dispatch, self.calls, args)?;
                let send = image_generation::execute(request, &self.context);
                return Ok(send.await.map_err(failure)?.body);
            }
            Embed => {
                let fields = media::body(&kind, args)?;
                let request = EmbeddingRequest {
                    model_id: self.model_id,
                    call_id,
                    request: media::embedding_request(&state, &self.model, &fields)?,
                    calls: self.calls,
                };
                let send = embedding::execute(&self.dispatch, request, &self.context);
                let result = send.await.map_err(failure)?;
                (convert(&result.response)?, result.upstream_headers)
            }
            Moderate => {
                let request = ModerationRequest {
                    dispatch: self.dispatch,
                    model_id: self.model_id,
                    call_id,
                    request: convert(&media::body(&kind, args)?)?,
                    calls: self.calls,
                };
                let send = moderation::execute(request, &self.context);
                let result = send.await.map_err(failure)?;
                (convert(&result.response)?, result.upstream_headers)
            }
        };
        Ok(media::stamp(body, &headers))
    }
}
fn image_request(
    model_id: String,
    call_id: String,
    dispatch: Arc<Dispatch>,
    calls: Arc<Calls>,
    mut args: RequestMap,
) -> Result<ImageGenerationRequest, GenericError> {
    Ok(ImageGenerationRequest {
        model_id,
        call_id,
        dispatch,
        calls,
        prompt: convert(&args.shift_remove("prompt"))?,
        optional_params: args,
    })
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
fn stamp_route(fields: &mut RequestMap, base: Json, id: Json) {
    let entry = fields
        .entry("_hidden_params".to_owned())
        .or_insert_with(|| Json::Object(RequestMap::new()));
    if let Json::Object(metadata) = entry {
        metadata.entry("api_base".to_owned()).or_insert(base);
        metadata
            .entry("additional_headers".to_owned())
            .or_insert_with(|| Json::Object(RequestMap::new()));
        metadata.insert("model_id".to_owned(), id);
    }
}
