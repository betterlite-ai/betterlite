use std::sync::{Arc, PoisonError};
use std::time::Instant;

use crate::app::inference::prompt_runtime::PromptRuntime;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_provider::bedrock_dispatch::runtime::mantle_globals;
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::completion_ports::fallback_cooldown::LoggedFallbacks;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_router_ports::completion_ports::metrics::MetricsAdapter;
use betterlite_router_ports::completion_ports::prompts::PromptsAdapter;
use betterlite_router_ports::completion_ports::reasoning::ReasoningAdapter;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_router_ports::completion_ports::routing::eligibility::DeploymentHealth;
use betterlite_router_ports::completion_ports::scheduler::SchedulerAdapter;
use betterlite_router_ports::completion_ports::stamps::StampsAdapter;
use betterlite_router_ports::completion_ports::streams::{StreamHelpersAdapter, StreamsAdapter};
use betterlite_router_ports::completion_ports::sync_bridge::ThreadBridge;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_wrapper::metadata::ResponseMetadataUpdater;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletionParts;
use betterlite_sdk::router_completion::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, FallbackStreamHelpers,
    PromptManagement, ReasoningSteps, RouterMetrics, Schedulers, StreamWrappers,
};
use betterlite_sdk::silent_experiment::SilentExperiments;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::Utc;
use tokio::runtime::Handle;

use super::deadlines::TimedClients;
use super::inputs::Inputs;
use super::source::CheckedSource;
use super::{RouterPortError, RouterSeam};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::gateway_compaction::LoopbackCompaction;
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::router_core::RouterServices;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

struct Base {
    source: Arc<dyn RouterSource>,
    routing: Arc<RoutingAdapter>,
    fallbacks: Arc<dyn FallbackRuns>,
    clients: Arc<dyn DeploymentClients>,
    scheduler: Arc<dyn Schedulers>,
    prompts: Arc<dyn PromptManagement>,
}

struct SourcePorts {
    stamps: Arc<dyn ErrorStamps>,
    helpers: Arc<dyn FallbackStreamHelpers>,
    streams: Arc<dyn StreamWrappers>,
    reasoning: Arc<dyn ReasoningSteps>,
    compaction: Arc<dyn Compaction>,
    metrics: Arc<dyn RouterMetrics>,
    metadata: Arc<dyn ResponseMetadataUpdater>,
}

// the production selection adapter, which also answers GroupEligibility for B349's automatic router preview
fn routing_adapter(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    runtime: &RoutingRuntime,
    inputs: &Inputs,
) -> Result<Arc<RoutingAdapter>, RouterPortError> {
    let adapter = Arc::new(RoutingAdapter {
        // the selection reads the router through its optional checks, reconciled before each pick
        source: Arc::new(CheckedSource {
            handle: Arc::clone(&seam.router),
            services: Arc::clone(&inputs.router_services),
            state: Arc::downgrade(state),
            runtime: Handle::current(),
        }),
        config: Arc::new(inputs.routing_config(seam.config, runtime)?),
    });
    if let Some(hook) = &inputs.pre_routing {
        *hook
            .eligibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&adapter);
    }
    Ok(adapter)
}

fn base_adapters(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    runtime: &RoutingRuntime,
    inputs: &Inputs,
) -> Result<Base, RouterPortError> {
    let router_handle = Arc::clone(&seam.router);
    let source: Arc<dyn RouterSource> = router_handle;
    let routing = routing_adapter(state, seam, runtime, inputs)?;
    let walk = FallbacksAdapter {
        source: Arc::clone(&source),
        config: Arc::new(inputs.fallbacks_config(state, seam.config)),
    };
    let fallbacks: Arc<dyn FallbackRuns> = Arc::new(LoggedFallbacks {
        walk,
        service: Arc::clone(&runtime.cooldowns),
        clock: Utc::now,
    });
    let timed = TimedClients::new(Arc::clone(&source), seam.config, &inputs.timeouts);
    let clients: Arc<dyn DeploymentClients> = Arc::new(timed);
    let prompts: Arc<dyn PromptManagement> = Arc::new(PromptsAdapter {
        source: Arc::clone(&source),
        routing: Arc::<RoutingAdapter>::clone(&routing),
        clients: Arc::clone(&clients),
        compiler: Arc::<PromptRuntime>::clone(PromptRuntime::for_server(state)),
    });
    Ok(Base {
        scheduler: Arc::new(SchedulerAdapter {
            source: Arc::clone(&source),
            config: Arc::new(inputs.scheduler_config()),
        }),
        source,
        routing,
        fallbacks,
        clients,
        prompts,
    })
}

fn source_ports(
    state: &ServerState,
    base: &Base,
    inputs: &Inputs,
    runtime: &RoutingRuntime,
    summary: &Arc<RouterSummary>,
) -> SourcePorts {
    let router_counters = Arc::clone(&runtime.counters);
    let metadata = AttemptMetadata {
        service: state.cost_service.service.as_ref().ok().map(Arc::clone),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::clone(&inputs.counter),
        }),
        detailed_timing: state.config.sections.detailed_timing.enabled,
        vertex: state.config.sections.vertex_credential_sources.clone(),
        mantle: attempt_mantle(state),
    };
    SourcePorts {
        stamps: Arc::new(StampsAdapter {
            source: Arc::clone(&base.source),
        }),
        helpers: Arc::new(StreamHelpersAdapter {
            source: Arc::clone(&base.source),
        }),
        streams: Arc::new(StreamsAdapter {
            source: Arc::clone(&base.source),
            fallbacks: Arc::clone(&base.fallbacks),
        }),
        reasoning: Arc::new(ReasoningAdapter {
            source: Arc::clone(&base.source),
            params: Arc::clone(&inputs.params),
        }),
        compaction: Arc::new(LoopbackCompaction {
            adapter: inputs.compaction(Arc::clone(&base.source), Arc::clone(summary)),
        }),
        metrics: Arc::new(MetricsAdapter {
            source: Arc::clone(&base.source),
            counters: router_counters,
        }),
        metadata: Arc::new(metadata),
    }
}

fn parts_from(
    base: Base,
    ports: SourcePorts,
    async_target: Arc<dyn CallTarget>,
    sync_target: Arc<dyn CallTarget>,
) -> RouterCompletionParts {
    let runtime = Handle::current();
    RouterCompletionParts {
        api_base: Arc::new(RuntimeApiBase::bundled()),
        routing: base.routing,
        stamps: ports.stamps,
        fallbacks: base.fallbacks,
        helpers: ports.helpers,
        streams: ports.streams,
        reasoning: ports.reasoning,
        compaction: ports.compaction,
        scheduler: base.scheduler,
        metrics: ports.metrics,
        clients: base.clients,
        prompts: base.prompts,
        silent: SilentExperiments {
            runtime: runtime.clone(),
        },
        clock: Arc::new(SdkRuntime {
            start: Instant::now(),
        }),
        metadata: ports.metadata,
        bridge: Arc::new(ThreadBridge { runtime }),
        async_target,
        sync_target,
    }
}

pub(super) struct Built {
    pub(super) completion: RouterCompletionParts,
    pub(super) services: Arc<RouterServices>,
    pub(super) eligibility: Arc<dyn DeploymentHealth>,
}

pub(super) fn parts(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    async_target: Arc<dyn CallTarget>,
    sync_target: Arc<dyn CallTarget>,
    summary: &Arc<RouterSummary>,
) -> Result<Built, RouterPortError> {
    let runtime = seam.runtime.ok_or(RouterPortError::MissingTokenLimits)?;
    let inputs = Inputs::load(state, seam)?;
    let base = base_adapters(state, seam, runtime, &inputs)?;
    let ports = source_ports(state, &base, &inputs, runtime, summary);
    Ok(Built {
        eligibility: Arc::<RoutingAdapter>::clone(&base.routing),
        completion: parts_from(base, ports, async_target, sync_target),
        services: inputs.router_services,
    })
}

// resolve_mantle_region's globals: the proxy's Mantle settings over the environment's AWS regions
pub(crate) fn attempt_mantle(state: &ServerState) -> MantleGlobals {
    let sections = &state.config.sections;
    let endpoints = &sections.bedrock_aws_endpoints;
    let regions = RegionInputs {
        environment_region_name: endpoints.aws_region_name.as_deref(),
        environment_region: endpoints.aws_region.as_deref(),
        session_region: endpoints.session_region.as_deref(),
    };
    mantle_globals(&sections.bedrock_mantle_inputs, regions)
}
