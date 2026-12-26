mod media;
pub(super) mod relay;
mod resources;

use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::loader::startup::process_environment;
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
use betterlite_openai::chat::{MockSettings, deployment::ChatDeployment, execution::ChatExecutor};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::{error::plain_error, ports::WrapperClock};
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_sdk::router_call_types::RouterCallType;
use betterlite_sdk::router_call_types::ports::{Answer, Executor};
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use betterlite_transcribe::vector_store_contracts::executor::DirectEmbeddingExecutor;
use chrono::Utc;
use rand::{SeedableRng as _, rngs::StdRng};
use secrecy::SecretString;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::completion::setup::{openai_defaults, redactor};

use self::Input::{Embed, Moderate};
use self::Operation::{Image, Sdk};

#[derive(Clone, Copy)]
enum Operation {
    Sdk(&'static str),
    Input(Input),
    Image,
}
#[derive(Clone, Copy)]
enum Input {
    Embed,
    Moderate,
}
struct Provider(Operation, ProxiedClient);
struct Calls(ChatExecutor);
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
) -> Vec<(String, Executor)> {
    let routes = [
        ("embedding", Operation::Input(Embed)),
        ("aembedding", Operation::Input(Embed)),
        ("image_generation", Image),
        ("aimage_generation", Image),
        ("moderation", Operation::Input(Moderate)),
        ("aretrieve_batch", Sdk("aretrieve_batch")),
        ("avector_store_search", Sdk("asearch")),
        ("vector_store_search", Sdk("search")),
    ];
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
            .then_some((name, Sdk(name)))
        });
    let http: Executor = Arc::new(relay::Http(client.clone(), clock));
    routes
        .into_iter()
        .chain(sdk)
        .map(|(name, operation)| {
            let executor: Executor = Arc::new(Provider(operation, client.clone()));
            (name.to_owned(), executor)
        })
        .chain([(ALLM_PASSTHROUGH_ROUTE.to_owned(), http)])
        .collect()
}

fn failed<E: Display>(error: E) -> GenericError {
    GenericError::from(plain_error(&format!(
        "router endpoint request failed: {error}"
    )))
}

pub(super) fn convert<T: DeserializeOwned, S: Serialize>(input: &S) -> Result<T, GenericError> {
    serde_json::to_vec(input)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(failed)
}

pub(super) fn direct(client: &ProxiedClient) -> Result<DirectEmbeddingExecutor, GenericError> {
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
        redactor: redactor().map_err(failed)?,
        model_cost,
    };
    Ok(DirectEmbeddingExecutor {
        executor,
        deployments: Vec::new(),
        defaults: openai_defaults(&process_environment()),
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

    fn prepare(self, client: &ProxiedClient) -> Result<Attempt, GenericError> {
        let session = direct(client)?;
        let deployment = self.resolve(&session)?;
        let model_id = deployment.model_id.clone();
        let dispatch = Arc::new(Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        ));
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            privacy: false,
            deadline: None,
        });
        Ok(Attempt {
            model_id,
            dispatch,
            context,
            calls: Arc::new(Calls(session.executor)),
        })
    }
}

#[async_trait]
impl GenericCallExecutor for Provider {
    async fn call(&self, request: GenericRequest) -> Answer {
        let args = request.args;
        let target: Target = convert(&args)?;
        let mut hidden = RequestMap::new();
        if let Some(id) = target.model_info.as_ref().and_then(|info| info.get("id")) {
            hidden.insert("model_id".to_owned(), id.clone());
        }
        let mut outcome = match self.0 {
            Sdk(name) => resources::invoke(name, args)?,
            Image => GenericOutcome::Json(target.prepare(&self.1)?.image(args).await?),
            Operation::Input(kind) => {
                GenericOutcome::Json(target.prepare(&self.1)?.execute(kind, args).await?)
            }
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
