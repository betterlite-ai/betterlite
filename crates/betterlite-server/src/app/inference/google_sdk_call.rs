pub mod adapter;
pub mod executors;
mod tests;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::user_agent;
use betterlite_core::api::genai::chat_call::GenerateContentOutcome as AdapterOutcome;
use betterlite_core::api::genai::generate_content::GenerateContentAnswer;
use betterlite_core::api::genai_http::service::{
    AsyncGenerateContentOutcome, GenerateContentOutcome as NativeOutcome,
};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::ollama_chat::ids::RandomIds;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::genai::session::call::GenaiCall;
use betterlite_vertex::genai::session::clients::NativeClients;
use betterlite_vertex::genai::session::{Entry, GenaiSession, SessionParts, logging_env};
use betterlite_vertex::google_native_content::response::GenerateContentResponse;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::{self, Stream};
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::adapter::ChatAdapter;
use crate::app::agents::services::a2a_lookup::RegistryA2aLookup;
use crate::app::inference::google_generation::agent::failure::a2a_class;
use crate::app::inference::google_generation::agent::{A2A_PREFIX, A2aCompletion};
use crate::app::inference::router_routing::failure::{class_failure, stream_failure};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

// litellm.agenerate_content's named parameters; every other key of **data lands in its **kwargs
const NAMED_ARGUMENTS: [&str; 9] = [
    "model",
    "contents",
    "config",
    "tools",
    "extra_headers",
    "extra_query",
    "extra_body",
    "timeout",
    "custom_llm_provider",
];

// litellm.google_genai's SDK call on the server: one session for every call, and the chat executor its adapter sends through.
pub struct GoogleSdkCall {
    // B10197's countTokens translator reads the same session
    pub session: GenaiSession,
    // the router seam's: the adapter finds the picked row among that router's own deployments, never config.yaml's
    pub executor: Arc<ChatExecutor>,
    // litellm.acompletion for an a2a/ model, which no model_list row serves
    pub(crate) a2a: A2aCompletion,
}

impl GoogleSdkCall {
    pub fn new(
        state: &Arc<ServerState>,
        environment: &BTreeMap<String, String>,
        executor: Arc<ChatExecutor>,
    ) -> Result<Self, RedactionError> {
        let sections = &state.config.sections;
        let catalog = Arc::clone(&state.shared.model_cost.load().catalog);
        let counter = runtime_counter(&state.config, &Arc::new(executor.client.clone()), &catalog)
            .inspect_err(|error| tracing::warn!(%error, "A2A replies get no usage estimate"));
        let a2a = A2aCompletion {
            client: executor.client.clone(),
            agents: RegistryA2aLookup {
                registry: Arc::clone(&state.shared.agents.registry),
            },
            ids: Arc::new(RandomIds),
            counter: counter.ok().map(Arc::new),
        };
        let session = GenaiSession::new(SessionParts {
            environment: environment.clone(),
            studio: sections.studio_identity.clone(),
            vertex: sections.vertex_credential_sources.clone(),
            schema: sections.vertex_schema_shaping.clone(),
            request_timeout: sections.routing_timeouts.global,
            catalog,
            clients: NativeClients::new(state.shared.client.clone(), user_agent(environment)),
            clock: Arc::new(SystemClock),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            aws: Arc::new(state.shared.aws_credentials.clone()),
        });
        Ok(Self {
            session,
            executor,
            a2a,
        })
    }

    pub async fn call(
        &self,
        data: JsonMap,
        logging: &mut LoggingState,
        entry: Entry,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Box::pin(self.answer(data, logging, entry))
            .await
            .map_err(|class| class_failure(&class))
    }

    // The call with LiteLLM's exception class kept, which the router's retry and cooldown checks read
    pub(crate) async fn answer(
        &self,
        data: JsonMap,
        logging: &mut LoggingState,
        entry: Entry,
    ) -> Result<MessagesOutcome, ErrorClass> {
        // the proxy reads the id the router wrote into the shared metadata dict, and a JSON map does not share it back
        let model_id = data
            .get("litellm_metadata")
            .and_then(JsonValue::as_object)
            .and_then(|metadata| metadata.get("model_info"))
            .and_then(JsonValue::as_object)
            .and_then(|info| info.get("id"))
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let adapter = ChatAdapter {
            executor: Arc::clone(&self.executor),
            deployment: routed_deployment(&self.executor, &data),
        };
        let agent = data
            .get("model")
            .and_then(JsonValue::as_str)
            .and_then(|model| model.strip_prefix(A2A_PREFIX))
            .map(str::to_owned);
        let call = genai_call(data)?;
        let timeout = call
            .timeout()
            .map_err(|error| plain_error(&error.to_string()))?;
        let sink = TracingSink;
        let env = logging_env(&self.session.redactor, &sink);
        let mut log = LogContext {
            state: logging,
            env: &env,
        };
        let request = call.request(timeout);
        let answer = match agent {
            Some(name) => Box::pin(self.session.run(&request, &self.a2a, &mut log, entry))
                .await
                .map_err(|failure| a2a_class(failure, &name, &self.session.redactor))?,
            None => Box::pin(self.session.run(&request, &adapter, &mut log, entry))
                .await
                .map_err(|failure| failure.class)?,
        };
        let mut hidden = JsonMap::new();
        if let Some(id) = model_id {
            hidden.insert("model_id".to_owned(), JsonValue::String(id));
        }
        answered(answer, hidden)
    }
}

// The router's id, the configured row's (original_model_id), else the model: a row without model_info.id hashes apart in the router
fn routed_deployment(executor: &ChatExecutor, data: &JsonMap) -> Option<ChatDeployment> {
    let info = data
        .get("litellm_metadata")
        .and_then(JsonValue::as_object)
        .and_then(|metadata| metadata.get("model_info"))
        .and_then(JsonValue::as_object);
    let model = data.get("model").and_then(JsonValue::as_str);
    ["id", "original_model_id"]
        .into_iter()
        .filter_map(|key| info?.get(key)?.as_str())
        .find_map(|id| {
            executor
                .deployments
                .iter()
                .find(|deployment| deployment.model_id == id)
        })
        .or_else(|| {
            executor
                .deployments
                .iter()
                .find(|deployment| Some(deployment.litellm_model.as_str()) == model)
        })
        .cloned()
}

// **data bound the way Python binds keyword arguments: the named ones by name, the rest as kwargs
fn genai_call(mut data: JsonMap) -> Result<GenaiCall, ErrorClass> {
    let mut named = JsonMap::new();
    for name in NAMED_ARGUMENTS {
        if let Some(value) = data.remove(name) {
            named.insert(name.to_owned(), value);
        }
    }
    named.insert("kwargs".to_owned(), JsonValue::Object(data));
    converted(JsonValue::Object(named))
}

fn answered(
    answer: GenerateContentAnswer<GenerateContentResponse>,
    hidden: JsonMap,
) -> Result<MessagesOutcome, ErrorClass> {
    let body = match answer {
        GenerateContentAnswer::Mock(json) => converted(json)?,
        GenerateContentAnswer::Adapter(AdapterOutcome::Response(response)) => converted(response)?,
        GenerateContentAnswer::Native(NativeOutcome::Response(response))
        | GenerateContentAnswer::AsyncNative(AsyncGenerateContentOutcome::Response(response)) => {
            converted(response)?
        }
        GenerateContentAnswer::Adapter(AdapterOutcome::Stream(events)) => {
            return Ok(streamed(events, hidden));
        }
        GenerateContentAnswer::Native(NativeOutcome::Stream(blocking)) => {
            return Ok(streamed(blocking.iterator, hidden));
        }
        GenerateContentAnswer::AsyncNative(AsyncGenerateContentOutcome::Stream(asynchronous)) => {
            let events = stream::unfold(asynchronous.iterator, |mut iterator| async move {
                let event = iterator.next_event().await.transpose()?;
                Some((event, iterator))
            });
            return Ok(streamed(events, hidden));
        }
    };
    Ok(MessagesOutcome::Message { body, hidden })
}

// The provider's frames are SSE text already, so each one stays raw bytes for the guardrail wrapper
fn streamed<Events, Failure>(events: Events, hidden: JsonMap) -> MessagesOutcome
where
    Events: Stream<Item = Result<Vec<u8>, Failure>> + Send + 'static,
    Failure: Display,
{
    let items: ItemStream = events
        .map(|event| {
            event
                .map(|frame| StreamItem::Bytes(Bytes::from(frame)))
                .map_err(|error| stream_failure(error.to_string()))
        })
        .boxed();
    MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden,
    }
}

// One JSON shape into another through serde, the way every JSON type here reads the others
pub(crate) fn converted<Source, Target>(value: Source) -> Result<Target, ErrorClass>
where
    Source: Serialize,
    Target: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value::<Target>)
        .map_err(|error| {
            plain_error(&format!(
                "the generate content data does not convert: {error}"
            ))
        })
}
