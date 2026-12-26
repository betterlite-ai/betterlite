mod media;
pub(super) mod relay;
mod resources;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::dispatch::{
    Dispatch, NoRules, embedding, image_generation, log::TracingCallLog, moderation,
};
use betterlite_core::mock::{chat::response as mock_chat, embedding::response as mock_embedding};
use betterlite_core::operation::{
    Entry, call_types::entry_for, embedding::EmbeddingRequest,
    image_generation::ImageGenerationRequest, moderation::ModerationRequest,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::{MockSettings, execution::ChatExecutor};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::{error::plain_error, ports::WrapperClock};
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use chrono::Utc;
use rand::{SeedableRng as _, rngs::StdRng};
use secrecy::SecretString;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::completion::setup::{openai_defaults, redactor};

use self::Input::{Embed, Moderate};
enum Input {
    Embed,
    Moderate,
}
struct Provider(Arc<Calls>);
struct Calls(DirectEmbeddingExecutor, Arc<dyn WrapperClock>);
struct Attempt {
    model_id: String,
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
) -> Result<Vec<(String, Executor)>, GenericError> {
    let calls = Calls(direct(client, openai_defaults(&env))?, Arc::clone(&clock));
    let executor: Executor = Arc::new(Provider(Arc::new(calls)));
    let sdk = RouterCallType::ALL
        .iter()
        .copied()
        .map(RouterCallType::as_str)
        .chain(["text_completion", "atext_completion"])
        .filter_map(|name| {
            let entry = entry_for(name.parse().ok()?)?;
            matches!(
                entry,
                Entry::TextCompletion | Entry::Responses | Entry::ImageEdit | Entry::ContainerCall
            )
            .then_some(name)
        });
    let mut entries = relay::routes(client, clock, env)?;
    for name in sdk.chain([
        "embedding",
        "aembedding",
        "image_generation",
        "aimage_generation",
        "moderation",
        "aretrieve_batch",
        "avector_store_search",
        "vector_store_search",
    ]) {
        entries.push((name.to_owned(), Arc::clone(&executor)));
    }
    Ok(entries)
}

fn failed<E>(error: E) -> GenericError
where
    E: Display,
{
    GenericError::from(plain_error(&format!(
        "router endpoint request failed: {error}"
    )))
}

pub(super) fn convert<T, S>(input: &S) -> Result<T, GenericError>
where
    T: DeserializeOwned,
    S: Serialize,
{
    serde_json::to_vec(input)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(failed)
}

pub(super) fn direct(
    client: &ProxiedClient,
    defaults: OpenAiDefaults,
) -> Result<DirectEmbeddingExecutor, GenericError> {
    let model_cost = Arc::new(CatalogStore::bundled());
    let catalog = Arc::clone(&model_cost.load().catalog);
    let supported = CompletionCatalog::new(&catalog);
    let executor = ChatExecutor {
        vertex_dispatch_settings: VertexDispatchSettings::default(),
        vertex_chat: None,
        client: client.clone(),
        deployments: Vec::new(),
        catalog: CatalogCapabilities {
            chat_models: supported.chat_models,
            text_models: supported.text_models,
        },
        random: Mutex::new(StdRng::seed_from_u64(0_u64)),
        clock: || Utc::now().timestamp().unsigned_abs(),
        next_id: Uuid::new_v4,
        mock: MockSettings::default(),
        mock_chat,
        mock_embedding,
        redactor: redactor().map_err(|error| GenericError::from(error.class))?,
        model_cost,
    };
    Ok(DirectEmbeddingExecutor {
        executor,
        deployments: Vec::new(),
        defaults,
        catalog,
    })
}

impl Target {
    fn resolve(self, session: &DirectEmbeddingExecutor) -> Result<ChatDeployment, GenericError> {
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
        let mut target = ChatDeployment::resolve(&deployment, &session.defaults).map_err(failed)?;
        target.organization = self.organization.or(target.organization);
        Ok(target)
    }

    fn prepare(self, calls: &Arc<Calls>) -> Result<Attempt, GenericError> {
        let deployment = self.resolve(&calls.0)?;
        let model_id = deployment.model_id.clone();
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
        let args = request.args;
        let mut target: Target = convert(&args)?;
        let mut hidden = RequestMap::new();
        let id = target
            .model_info
            .take()
            .and_then(|mut info| info.shift_remove("id"));
        let base = args.get("api_base").cloned().unwrap_or(Json::Null);
        hidden.insert("api_base".to_owned(), base);
        hidden.insert("model_id".to_owned(), id.unwrap_or(Json::Null));
        let headers = Json::Object(RequestMap::new());
        hidden.insert("additional_headers".to_owned(), headers);
        let mut outcome = match request.call_type.as_str() {
            "vector_store_search" => return resources::invoke("search", args),
            "avector_store_search" => return resources::invoke("asearch", args),
            "image_generation" | "aimage_generation" => {
                GenericOutcome::Json(target.prepare(&self.0)?.image(args).await?)
            }
            "embedding" | "aembedding" => {
                GenericOutcome::Json(target.prepare(&self.0)?.execute(Embed, args).await?)
            }
            "moderation" => {
                GenericOutcome::Json(target.prepare(&self.0)?.execute(Moderate, args).await?)
            }
            name => resources::invoke(name, args)?,
        };
        if let GenericOutcome::Json(Json::Object(fields)) = &mut outcome {
            fields
                .entry("_hidden_params".to_owned())
                .or_insert(Json::Object(hidden));
        }
        Ok(outcome)
    }
}

impl Attempt {
    async fn execute(self, kind: Input, mut args: RequestMap) -> Result<Json, GenericError> {
        let call_id = self.context.view().state.id.to_string();
        match kind {
            Embed => {
                let fields = ["input", "encoding_format", "dimensions", "user"];
                args.retain(|key, _| fields.contains(&key.as_str()));
                let request = EmbeddingRequest {
                    model_id: self.model_id,
                    call_id,
                    request: convert(&args)?,
                    calls: self.calls,
                };
                let result = embedding::execute(&self.dispatch, request, &self.context)
                    .await
                    .map_err(failed)?;
                convert(&result.response)
            }
            Moderate => {
                args.retain(|key, _| key == "input");
                let request = ModerationRequest {
                    dispatch: self.dispatch,
                    model_id: self.model_id,
                    call_id,
                    request: convert(&args)?,
                    calls: self.calls,
                };
                let result = moderation::execute(request, &self.context)
                    .await
                    .map_err(failed)?;
                convert(&result.response)
            }
        }
    }

    async fn image(self, mut args: RequestMap) -> Result<Json, GenericError> {
        let request = ImageGenerationRequest {
            model_id: self.model_id,
            call_id: self.context.view().state.id.to_string(),
            dispatch: self.dispatch,
            calls: self.calls,
            prompt: convert(&args.shift_remove("prompt"))?,
            optional_params: args,
        };
        let result = image_generation::execute(request, &self.context)
            .await
            .map_err(failed)?;
        Ok(result.body)
    }
}
