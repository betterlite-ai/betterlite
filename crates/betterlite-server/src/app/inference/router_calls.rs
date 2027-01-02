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
pub mod jev_log;
mod ocr_executor;
mod ports;
pub(crate) mod realtime_executors;
mod responses_executors;
pub(crate) mod responses_read_executors;
pub mod route_embedder;
pub(crate) mod slot;
pub(crate) mod stream_facts;
mod tests;
pub(crate) mod text_executors;
pub(crate) mod upload_handoff;
mod vector;
pub(crate) mod websocket_executors;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router_ports::call_ports::call_types::{Owners, call_types, vector::VectorAdapter};
use betterlite_router_ports::call_ports::fallbacks::BlockingFallbacksAdapter;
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
use betterlite_sdk::router_generic::ports::GenericDeployments;
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::video_executors;

use self::assistants::AssistantAdapter;
use self::attempt_executor::{attempt_executors, cooled_walks::install_fallbacks};
use self::audio_executors::{AudioExecutor, clients::for_single_calls};
use self::decisions::{ServerDecisions, executors::decisions_executors, server_decisions};
use self::image_executors::ImageExecutor;
use self::ports::{CallPorts, call_ports};
use self::responses_executors::responses_executors;
use self::upload_handoff::executors::{Uploads, upload_calls};
use self::websocket_executors::{WebsocketHandoffs, session_calls};
use self::{batch_calls::batch_calls, containers::container_sdk};
use self::{error::RouterCallsError, executors::passthrough};
use self::{responses_read_executors::responses_read_executors, text_executors::text_executors};
use crate::api::agents::collection_routes::processing::AgentRequestProcessing;
use crate::api::vector_search_routes::router_port::vector_store_executors;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::fine_tuning::executors::executors as fine_tuning_executors;
use crate::app::inference::google_agents::GoogleAgents;
use crate::app::inference::google_interactions::{SharedCalls, executors::interaction_executors};
use crate::app::inference::google_sdk_call::{GoogleSdkCall, executors::genai_executors};
use crate::app::inference::route_ports::rerank_executor;
// the /v1/messages gateway builds the same picker its calls' router attempts use, and chat_target stays private to inference
pub(crate) use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::router_completion::chat_target::attempt_logging;
use crate::app::inference::router_completion::{
    AssembledCompletion, RouterSeam, proxy_seam, router_completion as completion_parts,
};
use crate::app::inference::vector_files::executors::{FileRouting, vector_file_executors};
use crate::routes::embeddings::vertex::calls as embedding_calls;
use crate::shared_ports::cache::embedding::{CacheEmbedding, direct::DirectEmbedding};
use crate::state::ServerState;
type Executor = Arc<dyn GenericCallExecutor>;
pub(crate) type CallExecutors = Vec<(String, Executor)>;
type Deployments = Arc<dyn GenericDeployments>;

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
    pub(crate) interactions: SharedCalls,
    pub(crate) images: Arc<ImageExecutor>,
    pub(crate) websockets: Arc<WebsocketHandoffs>,
    pub(crate) uploads: Arc<Uploads>,
    pub(crate) generic: Arc<RouterGeneric>,
    pub(crate) deployments: Deployments,
    // the row resolution the router's own attempts run, for routes that dial their provider after the selection
    pub(crate) picker: Arc<ChatTarget>,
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
    assemble(state, seam, assembled, executors, sdk_call)
}

fn assemble(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    assembled: AssembledCompletion,
    mut executors: CallExecutors,
    genai: Arc<GoogleSdkCall>,
) -> Result<RouterCalls, RouterCallsError> {
    let mut ports = call_ports(state, seam, &assembled.completion)?;
    install_fallbacks(&mut ports, seam);
    let (containers, decisions, mut unwrapped) = unwrapped_executors(state)?;
    // A media attempt resolves the same startup rows and TLS overrides as the embedding cache.
    let (embedding, picker) = cache_executor(state, seam);
    let attempts = attempt_logging(state, seam)?;
    let interactions = interaction_executors(state, &mut executors, &attempts.exit)?;
    let (audio, images, uploads) =
        upload_calls(state, seam, &attempts, Arc::clone(&picker), &mut unwrapped)?;
    let mut listed = attempt_executors(unwrapped, executors, &attempts);
    let websockets = session_calls(state, &mut ports, &attempts, &picker, &mut listed);
    let batch = batch_calls(state, seam, ports.generic.clone(), listed.clone())?;
    let generic = bind_generic(&assembled, &ports, listed.clone())?;
    let agents = GoogleAgents::new(state, &generic, &state.shared.environment)
        .map_err(RouterCallsError::Agents)?;
    let cache = vec![(String::from("aembedding"), Arc::clone(&embedding))];
    let semantic = single_calls(&ports, cache)?;
    let (single, table, deployments) = single_and_table(state, ports, &generic, listed)?;
    Ok(RouterCalls {
        audio,
        batch: Arc::new(batch),
        completion: Arc::new(assembled.completion),
        containers,
        agents: Arc::new(agents),
        decisions,
        genai,
        interactions,
        images,
        websockets,
        uploads,
        generic,
        deployments,
        picker,
        call_types: table,
        realtime_failure: Arc::clone(&attempts.exit),
        single,
        semantic,
        embedding,
    })
}

fn unwrapped_executors(
    state: &ServerState,
) -> Result<(Arc<dyn ContainerSdk>, Arc<ServerDecisions>, CallExecutors), RouterCallsError> {
    let containers = container_sdk(state);
    let mut unwrapped = container_executors(&containers);
    unwrapped.extend(video_executors(video_client(state)?.entries()));
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    unwrapped.extend(decisions_executors(&decisions));
    Ok((containers, decisions, unwrapped))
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

fn cache_executor(state: &ServerState, seam: &RouterSeam<'_>) -> (Executor, Arc<ChatTarget>) {
    let deployments = Arc::new(ChatTarget::new(state, seam.config, &seam.calls));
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
    generic: &Arc<RouterGeneric>,
    executors: CallExecutors,
) -> Result<(Arc<RouterSingleCalls>, Arc<RouterCallTypes>, Deployments), RouterCallsError> {
    let single = single_calls(&ports, executors.clone())?;
    let deployments = Arc::clone(&ports.generic.deployments);
    let owned = Arc::clone(generic);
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
    let mut table = call_types(ports.source, owned, &ports.generic, executors, owners)
        .map_err(RouterCallsError::Executors)?;
    let types = Arc::get_mut(&mut table).ok_or(RouterCallsError::SharedTable)?;
    types.generic = Arc::new(FileRouting {
        engine: Arc::clone(&types.generic),
    });
    Ok((single, table, deployments))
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
