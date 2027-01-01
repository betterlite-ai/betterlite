mod assistants;
mod attempt_executor;
pub(crate) mod audio_executors;
mod batch_calls;
pub mod batch_cancel;
pub mod batch_create;
pub mod batch_retrieve;
pub mod classifier;
mod containers;
pub mod decisions;
pub mod embedder;
pub mod encoder;
pub mod error;
pub(crate) mod executors;
pub(crate) mod image_executors;
mod ports;
pub(crate) mod realtime_executors;
mod responses_executors;
pub(crate) mod responses_read_executors;
pub mod route_embedder;
pub(crate) mod slot;
pub(crate) mod stream_facts;
pub(crate) mod tests;
pub(crate) mod text_executors;
pub(crate) mod upload_handoff;
mod vector;

use crate::api::responses_routes::attempt::policy::Walks;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router_ports::call_ports::call_types::{Owners, call_types, vector::VectorAdapter};
use betterlite_router_ports::call_ports::fallbacks::BlockingFallbacksAdapter;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use betterlite_router_ports::router_source::{CallSource, draw_random};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_server_ops::semantic_cache::routed::RoutedEmbeddings;
use chrono::Utc;
use std::sync::Arc;
use tokio::time::Instant;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::resolution::CatalogTables;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds};
use betterlite_sdk::router_container::{container_executors, sdk::ContainerSdk};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::video_executors;

use self::audio_executors::{AudioExecutor, audio_executors, clients::for_single_calls};
use self::decisions::{ServerDecisions, executors::decisions_executors, server_decisions};
use self::image_executors::{ImageExecutor, image_executors};
use self::ports::{CallPorts, call_ports};
use self::{assistants::AssistantAdapter, attempt_executor::attempt_executors};
use self::{batch_calls::batch_calls, containers::container_sdk};
use self::{error::RouterCallsError, executors::passthrough};
use self::{realtime_executors::realtime_executors, responses_executors::responses_executors};
use self::{responses_read_executors::responses_read_executors, text_executors::text_executors};
use crate::api::agents::collection_routes::processing::AgentRequestProcessing;
use crate::api::vector_search_routes::router_port::vector_store_executors;
use crate::app::inference::completion_target::Client;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::fine_tuning::executors::executors as fine_tuning_executors;
use crate::app::inference::google_agents::GoogleAgents;
use crate::app::inference::google_sdk_call::{GoogleSdkCall, executors::genai_executors};
use crate::app::inference::route_ports::rerank_executor;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg, attempt_logging};
use crate::app::inference::router_completion::{
    AssembledCompletion, RouterSeam, proxy_seam, router_completion as completion_parts,
};
use crate::app::inference::vector_files::executors::{FileRouting, vector_file_executors};
use crate::routes::embeddings::vertex::calls as embedding_calls;
use crate::server::chat_setup::entry::RowInputs;
use crate::shared_ports::cache::embedding::{CacheEmbedding, direct::DirectEmbedding};
use crate::state::ServerState;

const BLOCKING_EMBEDDING: &str = "embedding";

type Executor = Arc<dyn GenericCallExecutor>;
pub(crate) type CallExecutors = Vec<(String, Executor)>;

// The router's calls every route reaches: chat and completion, the generic call types with their fallbacks, the single calls beside chat, and the batch calls.
#[derive(Clone)]
pub struct RouterCalls {
    pub(crate) audio: Arc<AudioExecutor>,
    pub(crate) batch: Arc<RouterBatchCalls>,
    pub(crate) completion: Arc<RouterCompletion>,
    pub(crate) containers: Arc<dyn ContainerSdk>,
    // the managed agent routes' processing over this generic call; its TLS settings fail at startup like the other calls
    pub(crate) agents: Arc<dyn AgentRequestProcessing<UserAPIKeyAuth>>,
    // the call without a router; the adecisions and asystemone executors hold this same instance
    pub(crate) decisions: Arc<ServerDecisions>,
    // the generate content session its executors hold, which the Google routes reuse
    pub(crate) genai: Arc<GoogleSdkCall>,
    pub(crate) images: Arc<ImageExecutor>,
    pub(crate) generic: Arc<RouterGeneric>,
    pub(crate) call_types: Arc<RouterCallTypes>,
    pub(crate) realtime_failure: Arc<FailureExit>,
    pub(crate) single: Arc<RouterSingleCalls>,
    // The cache has a single-text executor and shares the live router's clients and limits.
    pub(crate) semantic: Arc<dyn RoutedEmbeddings>,
    pub(crate) embedding: Executor,
}

// built once per process, so every route shares one router with its counters and scheduler
pub fn router_calls(state: &Arc<ServerState>) -> Result<RouterCalls, RouterCallsError> {
    let slot = &state.shared.router_calls;
    if let Some(kept) = slot.get() {
        return Ok(kept.clone());
    }
    let built = calls_over(state, &proxy_seam(state)?, completion_parts(state)?)?;
    Ok(slot
        .get_or_init(|| {
            let deps = &state.shared.cache_reinit.deps;
            let _executor = deps.embedding.set(Arc::clone(&built.embedding));
            let _previous = deps.routing.set(Arc::downgrade(&built.semantic));
            built
        })
        .clone())
}

// one router's calls over its seam: the slot passes config.yaml's router and its shared completion, a user_config build its own
pub(crate) fn calls_over(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    assembled: AssembledCompletion,
) -> Result<RouterCalls, RouterCallsError> {
    let chat = Arc::clone(&seam.calls.executor);
    let genai = GoogleSdkCall::new(state, &state.shared.environment, chat)
        .map_err(RouterCallsError::Genai)?;
    let sdk_call = Arc::new(genai);
    let mut executors = genai_executors(&sdk_call);
    executors.extend(text_executors(state, seam, &assembled.completion));
    executors.extend(passthrough(state)?);
    executors.extend(responses_executors(state, seam, Utc::now)?);
    executors.extend(fine_tuning_executors(state)?);
    executors.push(rerank_executor(state, seam)?);
    executors.extend(vector_store_executors(state)?);
    executors.extend(vector_file_executors(state)?);
    executors.extend(responses_read_executors(state, seam)?);
    // Router.embedding, which the semantic tool filter's blocking encoder calls, runs the provider call the semantic cache runs
    executors.push((
        String::from(BLOCKING_EMBEDDING),
        cache_executor(state, seam).0,
    ));
    assemble(state, seam, assembled, executors, sdk_call)
}

fn assemble(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    assembled: AssembledCompletion,
    executors: CallExecutors,
    genai: Arc<GoogleSdkCall>,
) -> Result<RouterCalls, RouterCallsError> {
    let mut ports = call_ports(state, seam, &assembled.completion)?;
    install_fallbacks(&mut ports);
    let containers = container_sdk(state);
    let mut unwrapped = container_executors(&containers);
    unwrapped.extend(video_executors(video_client(state)?.entries()));
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    unwrapped.extend(decisions_executors(&decisions));
    // A media attempt resolves the same startup rows and TLS overrides as the embedding cache.
    let (embedding, picker) = cache_executor(state, seam);
    let (audio, media) = audio_executors(state, seam, Arc::clone(&picker))?;
    unwrapped.extend(media);
    let attempts = attempt_logging(state, seam)?;
    let (images, image_calls) = image_executors(state, seam, &attempts, picker)?;
    unwrapped.extend(image_calls);
    let mut listed = attempt_executors(unwrapped, executors, &attempts);
    listed.extend(realtime_executors(state, &attempts));
    let batch = batch_calls(state, seam, ports.generic.clone(), listed.clone())?;
    let generic = bind_generic(&assembled, &ports, listed.clone())?;
    let agents = GoogleAgents::new(state, &generic, &state.shared.environment)
        .map_err(RouterCallsError::Agents)?;
    let cache = vec![(String::from("aembedding"), Arc::clone(&embedding))];
    let semantic = single_calls(&ports, cache)?;
    let (single, table) = single_and_table(state, ports, Arc::clone(&generic), listed)?;
    Ok(RouterCalls {
        audio,
        batch: Arc::new(batch),
        completion: Arc::new(assembled.completion),
        containers,
        agents: Arc::new(agents),
        decisions,
        genai,
        images,
        generic,
        call_types: table,
        realtime_failure: Arc::clone(&attempts.exit),
        single,
        semantic,
        embedding,
    })
}

fn install_fallbacks(ports: &mut CallPorts) {
    ports.generic.fallbacks = Arc::new(Walks(Arc::new(GenericFallbacksAdapter {
        source: Arc::clone(&ports.source),
        config: Arc::clone(&ports.fallbacks),
    })));
}

fn bind_generic(
    assembled: &AssembledCompletion,
    ports: &CallPorts,
    listed: CallExecutors,
) -> Result<Arc<RouterGeneric>, RouterCallsError> {
    let generic = Arc::new(
        RouterGeneric::new(ports.generic.clone(), listed).map_err(RouterCallsError::Executors)?,
    );
    // a messages summary runs through this RouterGeneric's own anthropic_messages, as llms/compaction.py does
    assembled.summary.bind_generic(&generic);
    Ok(generic)
}

// the deployment picker an executor reads a routed attempt's row with, over the seam's calls and the config's rows
fn chat_target(state: &ServerState, seam: &RouterSeam<'_>) -> ChatTarget {
    let runtimes = state.embedding_runtimes();
    ChatTarget {
        client: Arc::new(Client::over_calls(state, Arc::clone(&seam.calls))),
        rows: Arc::new(RowInputs::new(
            seam.config,
            state.shared.environment.clone(),
            Arc::clone(&seam.calls.executor.model_cost),
            Arc::clone(runtimes.azure),
        )),
        leg: Leg::Async,
    }
}

fn cache_executor(state: &ServerState, seam: &RouterSeam<'_>) -> (Executor, Arc<ChatTarget>) {
    let deployments = Arc::new(chat_target(state, seam));
    let direct = DirectEmbedding::new(state, Arc::clone(&deployments.rows));
    let calls = embedding_calls(
        Arc::clone(&seam.calls.executor),
        state.shared.cache_reinit.deps.vertex.clone(),
        state.embedding_runtimes(),
    );
    let embedding = CacheEmbedding {
        gateway: calls,
        deployments: Arc::<ChatTarget>::clone(&deployments),
        direct,
        redactor: Arc::clone(&state.redactor),
    };
    (Arc::new(embedding), deployments)
}

fn single_calls(
    ports: &CallPorts,
    executors: CallExecutors,
) -> Result<Arc<RouterSingleCalls>, RouterCallsError> {
    let calls = RouterSingleCalls::new(
        for_single_calls(&ports.generic.completion),
        Arc::new(BlockingFallbacksAdapter {
            source: Arc::clone(&ports.source),
            config: Arc::clone(&ports.fallbacks),
        }),
        Arc::new(PreCallChecksAdapter {
            source: Arc::clone(&ports.source),
            config: Arc::new(PreCallConfig::default()),
        }),
        executors,
    )
    .map_err(RouterCallsError::Executors)?;
    Ok(Arc::new(calls))
}

fn single_and_table(
    state: &Arc<ServerState>,
    ports: CallPorts,
    generic: Arc<RouterGeneric>,
    executors: CallExecutors,
) -> Result<(Arc<RouterSingleCalls>, Arc<RouterCallTypes>), RouterCallsError> {
    let single = single_calls(&ports, executors.clone())?;
    let weak = Arc::downgrade(state);
    let owners = Owners {
        fallbacks: ports.fallbacks,
        assistants: Arc::new(AssistantAdapter(Arc::downgrade(state))),
        embeddings: Arc::new(VectorAdapter {
            source: Arc::clone(&ports.source),
            single: Arc::clone(&single),
            direct: Arc::new(move || vector::direct(&weak)),
        }),
    };
    let mut table = call_types(ports.source, generic, &ports.generic, executors, owners)
        .map_err(RouterCallsError::Executors)?;
    let types = Arc::get_mut(&mut table).ok_or(RouterCallsError::SharedTable)?;
    types.generic = Arc::new(FileRouting {
        engine: Arc::clone(&types.generic),
    });
    Ok((single, table))
}

fn video_client(state: &ServerState) -> Result<VideoClient, RouterCallsError> {
    let sections = &state.config.sections;
    let shared = &state.shared;
    let mut catalog = CatalogTables::new(Arc::clone(&shared.model_cost));
    catalog.environment.clone_from(&shared.environment);
    let pool = Pool::new(&state.config, &shared.environment, &shared.client, None)
        .map_err(RouterCallsError::Videos)?;
    Ok(VideoClient {
        pool,
        clock: Box::new(SessionClock::start()),
        ids: Box::new(SessionIds),
        catalog,
        redactor: Arc::clone(&state.redactor),
        timeout_seconds: sections.routing_timeouts.global.seconds,
        python_router: false,
        drop_params: sections.drop_params.policy.global_drop_params,
        settings: sections.resource_sdk_settings.clone(),
    })
}

pub(super) fn call_source(executor: &Arc<ChatExecutor>) -> CallSource {
    let shared = Arc::clone(executor);
    CallSource {
        clock: Box::new(Instant::now),
        random: Box::new(move || draw_random(&shared)),
    }
}
