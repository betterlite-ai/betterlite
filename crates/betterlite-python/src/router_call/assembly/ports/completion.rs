use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_compaction::port::SummaryDispatch;
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
use betterlite_router_ports::completion_ports::clients::ClientsAdapter;
use betterlite_router_ports::completion_ports::compaction::CompactionAdapter;
use betterlite_router_ports::completion_ports::compaction::error::CompactionPortError;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_router_ports::completion_ports::metrics::MetricsAdapter;
use betterlite_router_ports::completion_ports::prompts::{PromptsAdapter, UnmanagedPrompts};
use betterlite_router_ports::completion_ports::reasoning::ReasoningAdapter;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_router_ports::completion_ports::scheduler::{SchedulerAdapter, SchedulerConfig};
use betterlite_router_ports::completion_ports::stamps::StampsAdapter;
use betterlite_router_ports::completion_ports::streams::{StreamHelpersAdapter, StreamsAdapter};
use betterlite_router_ports::completion_ports::sync_bridge::ThreadBridge;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::ports::{
    Compaction, DeploymentClients, ErrorStamps, FallbackRuns, FallbackStreamHelpers,
    PromptManagement, ReasoningSteps, RouterMetrics, Routing, Schedulers, StreamWrappers,
};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use betterlite_sdk::silent_experiment::SilentExperiments;

use super::super::BuildError;
use super::Wiring;
use super::config::{clients_config, routing_config};

struct RouterPorts {
    routing: Arc<dyn Routing>,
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
}

struct CompletionPorts {
    base: RouterPorts,
    source: SourcePorts,
}

struct SilentMetadata;

#[async_trait]
impl ResponseMetadataUpdater for SilentMetadata {
    #[cfg_attr(test, mutants::skip)]
    async fn update(&self, _hidden: Option<&mut JsonObject>, _update: MetadataUpdate<'_>) {}
}

#[cfg_attr(test, mutants::skip)]
fn routing_port(wiring: &Wiring) -> Arc<dyn Routing> {
    Arc::new(RoutingAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::new(routing_config(wiring)),
    })
}

#[cfg_attr(test, mutants::skip)]
fn fallbacks_port(wiring: &Wiring) -> Arc<dyn FallbackRuns> {
    Arc::new(FallbacksAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::clone(&wiring.backing.fallbacks),
    })
}

#[cfg_attr(test, mutants::skip)]
fn clients_port(wiring: &Wiring) -> Arc<dyn DeploymentClients> {
    Arc::new(ClientsAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::new(clients_config(&wiring.config)),
    })
}

#[cfg_attr(test, mutants::skip)]
fn scheduler_port(wiring: &Wiring) -> Arc<dyn Schedulers> {
    Arc::new(SchedulerAdapter {
        source: Arc::clone(&wiring.source),
        config: Arc::new(SchedulerConfig {
            scheduler: Some(Arc::clone(&wiring.scheduler)),
            timeouts: wiring.backing.timeouts,
        }),
    })
}

#[cfg_attr(test, mutants::skip)]
fn prompts_port(
    wiring: &Wiring,
    routing: Arc<dyn Routing>,
    clients: Arc<dyn DeploymentClients>,
) -> Arc<dyn PromptManagement> {
    Arc::new(PromptsAdapter {
        source: Arc::clone(&wiring.source),
        routing,
        clients,
        compiler: Arc::new(UnmanagedPrompts),
    })
}

#[cfg_attr(test, mutants::skip)]
fn router_ports(wiring: &Wiring) -> RouterPorts {
    let routing = routing_port(wiring);
    let clients = clients_port(wiring);
    let prompts = prompts_port(wiring, Arc::clone(&routing), Arc::clone(&clients));
    RouterPorts {
        routing,
        fallbacks: fallbacks_port(wiring),
        clients,
        scheduler: scheduler_port(wiring),
        prompts,
    }
}

#[cfg_attr(test, mutants::skip)]
fn compaction_port(wiring: &Wiring) -> Arc<dyn Compaction> {
    let summary: Arc<dyn SummaryDispatch<Error = CompactionPortError>> =
        Arc::clone(&wiring.state.summary);
    Arc::new(CompactionAdapter {
        source: Arc::clone(&wiring.source),
        tool_calls: Arc::clone(&wiring.state.tool_calls),
        tokens: Arc::clone(&wiring.state.tokens),
        armings: Arc::clone(&wiring.state.armings),
        turn_off_message_logging: wiring
            .config
            .sections
            .logging_privacy
            .turn_off_message_logging,
        enable_pre_call_checks: wiring
            .config
            .sections
            .static_eligibility
            .enable_pre_call_checks,
        summary,
    })
}

#[cfg_attr(test, mutants::skip)]
fn source_ports(wiring: &Wiring, base: &RouterPorts) -> SourcePorts {
    SourcePorts {
        stamps: Arc::new(StampsAdapter {
            source: Arc::clone(&wiring.source),
        }),
        helpers: Arc::new(StreamHelpersAdapter {
            source: Arc::clone(&wiring.source),
        }),
        streams: Arc::new(StreamsAdapter {
            source: Arc::clone(&wiring.source),
            fallbacks: Arc::clone(&base.fallbacks),
        }),
        reasoning: Arc::new(ReasoningAdapter {
            source: Arc::clone(&wiring.source),
            params: Arc::clone(&wiring.state.params),
        }),
        compaction: compaction_port(wiring),
        metrics: Arc::new(MetricsAdapter {
            source: Arc::clone(&wiring.source),
            counters: Arc::clone(&wiring.backing.counters),
        }),
    }
}

#[cfg_attr(test, mutants::skip)]
fn completion_ports(wiring: &Wiring) -> CompletionPorts {
    let base = router_ports(wiring);
    let source = source_ports(wiring, &base);
    CompletionPorts { base, source }
}

#[cfg_attr(test, mutants::skip)]
fn parts_from(
    wiring: &Wiring,
    ports: CompletionPorts,
    target: Arc<dyn CallTarget>,
) -> RouterCompletionParts {
    let CompletionPorts { base, source } = ports;
    RouterCompletionParts {
        api_base: Arc::new(RuntimeApiBase::bundled()),
        routing: base.routing,
        stamps: source.stamps,
        fallbacks: base.fallbacks,
        helpers: source.helpers,
        streams: source.streams,
        reasoning: source.reasoning,
        compaction: source.compaction,
        scheduler: base.scheduler,
        metrics: source.metrics,
        clients: base.clients,
        prompts: base.prompts,
        silent: SilentExperiments {
            runtime: wiring.runtime.clone(),
        },
        clock: Arc::clone(&wiring.clock),
        metadata: Arc::new(SilentMetadata),
        bridge: Arc::new(ThreadBridge {
            runtime: wiring.runtime.clone(),
        }),
        async_target: Arc::clone(&target),
        sync_target: target,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn build(
    wiring: &Wiring,
    target: Arc<dyn CallTarget>,
) -> Result<Arc<RouterCompletion>, BuildError> {
    let ports = completion_ports(wiring);
    let parts = parts_from(wiring, ports, target);
    Ok(Arc::new(RouterCompletion {
        parts: Arc::new(parts),
        settings: Arc::clone(&wiring.settings),
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    }))
}
