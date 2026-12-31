mod assistants;
mod batch_calls;
pub mod batch_cancel;
pub mod batch_create;
pub mod batch_retrieve;
pub mod classifier;
mod containers;
pub mod decisions;
pub mod embedder;
pub mod error;
pub(crate) mod executors;
mod ports;
pub(crate) mod realtime_executors;
pub mod route_embedder;
pub(crate) mod slot;
pub(crate) mod stream_facts;
mod tests;
mod vector;

use self::assistants::AssistantAdapter;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router_ports::call_ports::call_types::vector::VectorAdapter;
use betterlite_router_ports::call_ports::call_types::{Owners, call_types};
use betterlite_router_ports::call_ports::fallbacks::BlockingFallbacksAdapter;
use betterlite_router_ports::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use betterlite_router_ports::router_source::{CallSource, draw_random};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_server_ops::semantic_cache::routed::RoutedEmbeddings;
use std::sync::Arc;
use tokio::time::Instant;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::resolution::CatalogTables;
use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_sdk::router_container::container_executors;
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_sdk::router_video::client::{VideoClient, pool::Pool};
use betterlite_sdk::router_video::executor::video_executors;

use self::batch_calls::batch_calls;
use self::containers::container_sdk;
use self::decisions::executors::decisions_executors;
use self::decisions::{ServerDecisions, server_decisions};
use self::error::RouterCallsError;
use self::executors::passthrough;
use self::ports::{CallPorts, call_ports};
use self::realtime_executors::realtime_executors;
use crate::api::agents::collection_routes::processing::AgentRequestProcessing;
use crate::api::vector_search_routes::router_port::vector_store_executors;
use crate::app::inference::completion_target::Client;
use crate::app::inference::fine_tuning::executors::executors as fine_tuning_executors;
use crate::app::inference::google_agents::GoogleAgents;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::google_sdk_call::executors::genai_executors;
use crate::app::inference::route_ports::rerank_executor;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
// The batch builders also need the settings and counters kept alongside the shared parts.
use crate::app::inference::router_completion::{
    AssembledCompletion, RouterSeam, proxy_seam, router_completion as completion_parts,
};
use crate::routes::embeddings::vertex::calls as embedding_calls;
use crate::server::chat_setup::entry::RowInputs;
use crate::shared_ports::cache::embedding::CacheEmbedding;
use crate::shared_ports::cache::embedding::direct::DirectEmbedding;
use crate::state::ServerState;

// The call types a generic or single call can name, in lookup order.
pub(crate) type CallExecutors = Vec<(String, Arc<dyn GenericCallExecutor>)>;

// The router's calls every route reaches: chat and completion, the generic call types with their fallbacks, the single calls beside chat, and the batch calls.
#[derive(Clone)]
pub struct RouterCalls {
    pub batch: Arc<RouterBatchCalls>,
    pub completion: Arc<RouterCompletion>,
    pub containers: Arc<dyn ContainerSdk>,
    // the managed agent routes' processing over this generic call; its TLS settings fail at startup like the other calls
    pub agents: Arc<dyn AgentRequestProcessing<UserAPIKeyAuth>>,
    // the call without a router; the adecisions and asystemone executors hold this same instance
    pub decisions: Arc<ServerDecisions>,
    // the generate content session its executors hold, which the Google routes reuse
    pub genai: Arc<GoogleSdkCall>,
    pub generic: Arc<RouterGeneric>,
    pub call_types: Arc<RouterCallTypes>,
    pub single: Arc<RouterSingleCalls>,
    // The cache has a single-text executor and shares the live router's clients and limits.
    pub semantic: Arc<dyn RoutedEmbeddings>,
    pub embedding: Arc<dyn GenericCallExecutor>,
}

// The utility routes can be mounted on their own, without application()'s startup.
// An initialized gateway always uses its existing slot, even when it has no router.
pub(crate) async fn utility_router(state: &Arc<ServerState>) -> Result<(), RouterError> {
    let server = Arc::clone(state);
    let task = state.shared.client.tracker.spawn_blocking(move || {
        let shared = &server.shared;
        if shared.router.get().is_none() && !server.config.model_list.is_empty() {
            let construction = RouterConstruction::read(&shared.secrets, &shared.environment);
            shared
                .router
                .install_from_config(&server.config, false, construction)
                .map_err(|error| RouterError::from(error.to_string()))?;
        }
        router_calls(&server).map_err(|error| RouterError::from(error.to_string()))?;
        Ok(())
    });
    task.await
        .map_err(|error| RouterError::from(error.to_string()))?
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
    let genai = GoogleSdkCall::new(
        state,
        &state.shared.environment,
        Arc::clone(&seam.calls.executor),
    )
    .map_err(RouterCallsError::Genai)?;
    let sdk_call = Arc::new(genai);
    let mut executors = genai_executors(&sdk_call);
    executors.extend(passthrough(state)?);
    executors.extend(realtime_executors(state));
    executors.extend(fine_tuning_executors(state)?);
    executors.push(rerank_executor(state, seam)?);
    executors.extend(vector_store_executors(state)?);
    assemble(state, seam, assembled, executors, sdk_call)
}

fn assemble(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    assembled: AssembledCompletion,
    executors: CallExecutors,
    genai: Arc<GoogleSdkCall>,
) -> Result<RouterCalls, RouterCallsError> {
    let AssembledCompletion {
        completion,
        summary,
    } = assembled;
    let ports = call_ports(state, seam, &completion)?;
    let containers = container_sdk(state);
    let mut listed = container_executors(&containers);
    listed.extend(video_executors(video_client(state)?.entries()));
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    listed.extend(decisions_executors(&decisions));
    listed.extend(executors);
    let batch = batch_calls(state, seam, ports.generic.clone(), listed.clone())?;
    let generic = Arc::new(
        RouterGeneric::new(ports.generic.clone(), listed.clone())
            .map_err(RouterCallsError::Executors)?,
    );
    // a messages summary runs through this RouterGeneric's own anthropic_messages, as llms/compaction.py does
    summary.bind_generic(&generic);
    let agents = GoogleAgents::new(state, &generic, &state.shared.environment)
        .map_err(RouterCallsError::Agents)?;
    let embedding = cache_executor(state, seam);
    let semantic = single_calls(
        &ports,
        vec![(String::from("aembedding"), Arc::clone(&embedding))],
    )?;
    let (single, table) = single_and_table(state, ports, Arc::clone(&generic), listed)?;
    Ok(RouterCalls {
        batch: Arc::new(batch),
        completion: Arc::new(completion),
        containers,
        agents: Arc::new(agents),
        decisions,
        genai,
        generic,
        call_types: table,
        single,
        semantic,
        embedding,
    })
}

fn cache_executor(state: &ServerState, seam: &RouterSeam<'_>) -> Arc<dyn GenericCallExecutor> {
    let executor = &seam.calls.executor;
    let runtimes = state.embedding_runtimes();
    let rows = Arc::new(RowInputs::new(
        seam.config,
        state.shared.environment.clone(),
        Arc::clone(&executor.model_cost),
        Arc::clone(runtimes.azure),
    ));
    let direct = DirectEmbedding::new(state, Arc::clone(&rows));
    let deployments = Arc::new(ChatTarget {
        client: Arc::new(Client::over_calls(state, Arc::clone(&seam.calls))),
        rows,
        leg: Leg::Async,
    });
    let calls = embedding_calls(
        Arc::clone(executor),
        state.shared.cache_reinit.deps.vertex.clone(),
        runtimes,
    );
    Arc::new(CacheEmbedding {
        gateway: calls,
        deployments,
        direct,
        redactor: Arc::clone(&state.redactor),
    })
}

fn single_calls(
    ports: &CallPorts,
    executors: CallExecutors,
) -> Result<Arc<RouterSingleCalls>, RouterCallsError> {
    let calls = RouterSingleCalls::new(
        ports.generic.completion.clone(),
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
    let table = call_types(ports.source, generic, &ports.generic, executors, owners)
        .map_err(RouterCallsError::Executors)?;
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
