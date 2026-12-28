pub mod metrics;
pub mod service_events;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_logging::logging_service_events::pipeline::ServicePipeline;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use thiserror::Error;
use uuid::Uuid;

use self::metrics::LiveGuardrailMetrics;
use self::service_events::ServiceLogPreCall;
use crate::failure_hook::hook::FailureHook;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, ProxyCallback};
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::hook_execution::balancer::RouterGuardrailBalancer;
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails;
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder as _, MetadataGuardrailRecorder,
};
use crate::proxy_logging::adapters::HookParts;
use crate::proxy_logging::failure_ports::{FailureHookInputs, FailurePortsError, failure_hook};
use crate::proxy_logging::hook_ports::a2a_text::A2aResponseText;
use crate::proxy_logging::hook_ports::deferral::PolicyDeferral;
use crate::proxy_logging::hook_ports::deployments::RouterGuardrails;
use crate::proxy_logging::hook_ports::live::LiveGuardrails;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::state::install_hook_parts;
use crate::proxy_logging::stream_guardrails::error::StreamPartsError;
use crate::proxy_logging::stream_guardrails::{StreamParts, install_stream_parts};
use crate::proxy_logging::translations::error::TranslationsError;
use crate::proxy_logging::translations::stream::{RegistryTranslations, stream_translations};
use crate::proxy_logging::unified_hooks::clock::SystemClock;
use crate::proxy_logging::unified_hooks::hooks::{
    ProductionUnifiedHooks, UnifiedHooksError, unified_hooks,
};
use crate::server::ServerError;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

#[derive(Debug, Error)]
pub enum HooksServiceError {
    #[error(transparent)]
    Unified(#[from] UnifiedHooksError),
    #[error(transparent)]
    Translations(#[from] TranslationsError),
    #[error(transparent)]
    Failure(#[from] FailurePortsError),
    #[error("the guardrail balancer's random source did not start: {source}")]
    Random {
        #[from]
        source: SysError,
    },
    // the logging wiring answers a startup error that can carry this one, so it sits in a box
    #[error("the service event pipeline did not start: {source}")]
    Wiring { source: Box<ServerError> },
    #[error(transparent)]
    StreamParts(#[from] StreamPartsError),
}

// the ports one install shares: the held guardrails, the unified hooks and the translation registry
struct InstallPorts {
    live: Arc<LiveGuardrails>,
    unified: Arc<ProductionUnifiedHooks>,
    translations: Arc<RegistryTranslations>,
    deployments: Arc<dyn DeploymentGuardrails + Send + Sync>,
}

// LiteLLM's guardrail_list entries carry their initialized callback; the router list keeps the id, and the held class with that id names it
async fn callbacks_by_id(state: &ServerState) -> BTreeMap<String, Arc<dyn ProxyCallback>> {
    let listed = callbacks(&state.shared.proxy_logging).await;
    let mut by_id = BTreeMap::new();
    for guardrail in state.shared.guardrails.router_list.as_slice() {
        let Some(id) = &guardrail.id else {
            continue;
        };
        let Some(live) = state.shared.guardrails.classes.live(id).await else {
            continue;
        };
        let held = listed.iter().find(|callback| {
            callback
                .guardrail()
                .and_then(GuardrailCallback::as_live)
                .is_some_and(|found| Arc::ptr_eq(&found.live, &live))
        });
        if let Some(callback) = held {
            by_id.insert(id.clone(), Arc::clone(callback));
        }
    }
    by_id
}

// ProxyLogging.__init__'s guardrail execution; the balancer reads the callbacks registered by now
async fn hook_execution(
    state: &Arc<ServerState>,
    ports: &InstallPorts,
) -> Result<HookExecution, HooksServiceError> {
    let balancer = RouterGuardrailBalancer {
        guardrails: Vec::clone(&state.shared.guardrails.router_list),
        callbacks_by_id: callbacks_by_id(state).await,
        rng: Mutex::new(StdRng::try_from_rng(&mut SysRng)?),
    };
    Ok(HookExecution {
        unified: Arc::<ProductionUnifiedHooks>::clone(&ports.unified),
        balancer: Arc::new(balancer),
        bases: Arc::<LiveGuardrails>::clone(&ports.live),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: Some(Arc::new(LiveGuardrailMetrics {
            state: Arc::downgrade(state),
        })),
        sensitive_routing: state.shared.proxy_logging.sensitive_routing(),
        sink: Arc::new(NoSpans),
        clock: Arc::new(SystemClock),
    })
}

fn pipeline_execution(
    state: &ServerState,
    ports: &InstallPorts,
    hooks: Arc<HookExecution>,
) -> Arc<PipelineExecution> {
    let classes = Arc::clone(&state.shared.guardrails.classes);
    let executor = PipelineExecutor {
        lookup: Arc::<LiveGuardrails>::clone(&ports.live),
        unified: ports.unified.pipeline_hooks(),
        own_hooks: classes,
        pre_call_token: PreCallToken(Uuid::new_v4().simple().to_string()),
        // LiteLLM's add_guardrail_to_applied_guardrails_header
        record_applied: |data: &mut RequestData, guardrail_name: &str| {
            MetadataGuardrailRecorder.record(data, Some(guardrail_name));
        },
    };
    Arc::new(PipelineExecution {
        executor: Arc::new(executor),
        hooks,
        tool_calls: Arc::new(CallerToolCallStore::of_server(state)),
    })
}

// HookParts over the ports one install built, the failure hook and the server's one service pipeline
fn hook_parts(
    state: &ServerState,
    ports: InstallPorts,
    pipelines: Arc<PipelineExecution>,
    failure: Arc<FailureHook>,
    service_events: Arc<ServicePipeline>,
) -> HookParts {
    HookParts {
        execution: Arc::clone(&pipelines.hooks),
        pipelines,
        service_logging: Some(Arc::new(ServiceLogPreCall {
            pipeline: service_events,
        })),
        deferral: Arc::new(PolicyDeferral {
            policies: Arc::clone(&state.shared.policies.policies),
            logging: Arc::downgrade(&state.shared.proxy_logging),
        }),
        deployments: Some(ports.deployments),
        pipeline_callbacks: ports.live,
        a2a_text: Arc::new(A2aResponseText),
        stream_translation: ports.translations,
        failure,
    }
}

// the hooks service's parts and the stream wrapper's, over the one PipelineExecution both run
pub struct AssembledHooks {
    pub hooks: HookParts,
    pub stream: StreamParts,
}

pub async fn assemble(state: &Arc<ServerState>) -> Result<AssembledHooks, HooksServiceError> {
    let live = Arc::new(LiveGuardrails {
        logging: Arc::downgrade(&state.shared.proxy_logging),
    });
    let translations = stream_translations(state, Arc::<LiveGuardrails>::clone(&live))?;
    let ports = InstallPorts {
        live,
        unified: unified_hooks(state)?,
        translations: Arc::new(translations),
        deployments: Arc::new(RouterGuardrails {
            router: Arc::clone(&state.shared.router),
        }),
    };
    let execution = Arc::new(hook_execution(state, &ports).await?);
    let pipelines = pipeline_execution(state, &ports, execution);
    let failure = failure_hook(FailureHookInputs { state })?;
    let wiring = Slot::wiring(state).map_err(|source| HooksServiceError::Wiring {
        source: Box::new(source),
    })?;
    let stream = StreamParts {
        pipelines: Arc::clone(&pipelines),
        translations: Arc::<RegistryTranslations>::clone(&ports.translations),
        deployments: Some(Arc::clone(&ports.deployments)),
        pipeline_callbacks: Arc::<LiveGuardrails>::clone(&ports.live),
    };
    let service_events = Arc::clone(&wiring.pipeline);
    let hooks = hook_parts(state, ports, pipelines, failure, service_events);
    Ok(AssembledHooks { hooks, stream })
}

// startup builds the hooks service once init_callbacks registered every PROXY_HOOKS object, before the listener opens
pub async fn install_hooks(state: &Arc<ServerState>) -> Result<(), HooksServiceError> {
    let assembled = assemble(state).await?;
    let logging = &state.shared.proxy_logging;
    install_stream_parts(logging, assembled.stream)?;
    install_hook_parts(logging, assembled.hooks);
    Ok(())
}
