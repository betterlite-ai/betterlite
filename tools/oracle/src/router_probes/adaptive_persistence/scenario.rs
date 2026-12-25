use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use betterlite_router::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterWeights,
};
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_persistence::FLUSH_INTERVAL;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::flush::{FlushKind, flush};
use betterlite_router::adaptive_persistence::lifecycle::start;
use betterlite_router::adaptive_persistence::load::{
    cells_snapshot, load_state_from_db, pick_model,
};
use betterlite_router::adaptive_persistence::service::{
    AdaptivePersistence, AdaptivePersistenceParts,
};
use betterlite_router::adaptive_selection::default_preferences;
use betterlite_router::bandit_math::error::BanditMathError;
use betterlite_router::bandit_math::sampler::{QualitySampler, ScriptedSampler};
use indexmap::IndexMap;
use tokio::task::yield_now;
use tokio::time::advance;

use super::fake::FakeStore;
use super::wire::{
    CellOutput, Input, Output, Snapshot, StateRowOutput, Step, StepOutput, number, signal,
};
use crate::router_probes::error::OperationError;

impl From<AdaptivePersistenceError> for OperationError {
    fn from(error: AdaptivePersistenceError) -> Self {
        match error {
            AdaptivePersistenceError::Bandit(BanditMathError::SamplesExhausted) => {
                Self::SamplesExhausted {
                    message: BanditMathError::SamplesExhausted.to_string(),
                }
            }
            AdaptivePersistenceError::Bandit(other) => Self::InvalidRequest {
                message: other.to_string(),
            },
            refused @ (AdaptivePersistenceError::Selection(_)
            | AdaptivePersistenceError::MissingCell { .. }) => Self::InvalidRequest {
                message: refused.to_string(),
            },
        }
    }
}

fn invalid<T>(error: &T) -> OperationError
where
    T: Display + ?Sized,
{
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}

// the server composition root's parts, with the scripted sampler standing in for the Beta draw
fn parts(input: &Input, samples: Vec<f64>) -> Result<AdaptivePersistenceParts, OperationError> {
    let weights = AdaptiveRouterWeights::resolve(None).map_err(|error| invalid(&error))?;
    let mut preferences = IndexMap::with_capacity(input.available_models.len());
    for model in &input.available_models {
        preferences.insert(model.clone(), default_preferences());
    }
    Ok(AdaptivePersistenceParts {
        router_name: input.router_name.clone(),
        config: AdaptiveRouterConfig {
            available_models: input.available_models.clone(),
            weights,
        },
        preferences,
        costs: IndexMap::new(),
        sampler: QualitySampler::Scripted(Box::new(ScriptedSampler {
            samples,
            position: 0,
        })),
    })
}

fn cells(service: &AdaptivePersistence<FakeStore>) -> Vec<CellOutput> {
    cells_snapshot(service)
        .into_iter()
        .map(|cell| CellOutput {
            request_type: cell.request_type.to_string(),
            model: cell.model,
            alpha: signal(cell.alpha),
            beta: signal(cell.beta),
            samples: cell.samples,
            quality_mean: signal(cell.quality_mean),
        })
        .collect()
}

pub(super) async fn scenario(input: &Input) -> Result<Output, OperationError> {
    let samples = input
        .samples
        .iter()
        .map(|text| number(text, "sample"))
        .collect::<Result<Vec<_>, _>>()?;
    let store = Arc::new(FakeStore::new(
        &input.router_name,
        &input.rows,
        &input.failing_state_models,
        &input.failing_session_ids,
    )?);
    let mut services = Vec::with_capacity(input.writers.max(1));
    for _index in 0..input.writers.max(1) {
        let service = AdaptivePersistence::new(Arc::clone(&store), parts(input, samples.clone())?)?;
        services.push(Arc::new(service));
    }
    let mut steps = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        steps.push(run_step(&services, &store, step).await?);
    }
    Ok(Output {
        flush_interval_seconds: FLUSH_INTERVAL.as_secs(),
        steps,
    })
}

async fn run_step(
    services: &[Arc<AdaptivePersistence<FakeStore>>],
    store: &FakeStore,
    step: &Step,
) -> Result<StepOutput, OperationError> {
    let before = store.progress();
    let service = service_for(services, step)?;
    let selected = apply_step(service, step).await?;
    let queue = service.queue_size().await;
    let after = store.progress();
    let (state_rows, session_rows, cell_rows) = dump_rows(store, service, step);
    let (create_fields, update_fields) = if after.session_writes > before.session_writes {
        after.session_fields.clone()
    } else {
        (Vec::new(), Vec::new())
    };
    let flushed = after
        .state_writes
        .saturating_add(after.session_writes)
        .saturating_sub(before.state_writes.saturating_add(before.session_writes));
    Ok(StepOutput {
        kind: step.meta().0.to_owned(),
        state_pending: queue.state_pending,
        session_pending: queue.session_pending,
        max_state_seen: queue.max_state_seen,
        max_session_seen: queue.max_session_seen,
        flushed,
        db_state_count: after.state_rows,
        db_session_count: after.session_rows,
        state_writes: after.state_writes,
        session_writes: after.session_writes,
        create_fields,
        update_fields,
        state_rows,
        session_rows,
        cells: cell_rows,
        selected,
    })
}

fn service_for<'services>(
    services: &'services [Arc<AdaptivePersistence<FakeStore>>],
    step: &Step,
) -> Result<&'services Arc<AdaptivePersistence<FakeStore>>, OperationError> {
    let (kind, writer) = step.meta();
    let Some(service) = services.get(writer) else {
        return Err(OperationError::InvalidRequest {
            message: format!(
                "step {kind} names writer {writer}, but the run has {} writers",
                services.len()
            ),
        });
    };
    Ok(service)
}

// the dump step reports the stored rows and the loaded posterior, and every other step reports none
fn dump_rows(
    store: &FakeStore,
    service: &AdaptivePersistence<FakeStore>,
    step: &Step,
) -> (Vec<StateRowOutput>, Vec<Snapshot>, Vec<CellOutput>) {
    if matches!(step, Step::Dump { .. }) {
        let (states, sessions) = store.rows();
        return (states, sessions, cells(service));
    }
    (Vec::new(), Vec::new(), Vec::new())
}

// one step's effect on the production service; a select step names the model it picked
async fn apply_step(
    service: &Arc<AdaptivePersistence<FakeStore>>,
    step: &Step,
) -> Result<String, OperationError> {
    match step {
        Step::Start { .. } => Ok(start_step(service).await),
        Step::AddState {
            request_type,
            model_name,
            delta_alpha,
            delta_beta,
            ..
        } => {
            let delta = deltas(delta_alpha, delta_beta)?;
            add_state(service, *request_type, model_name, delta).await?;
            Ok(String::new())
        }
        Step::AddStateBulk {
            prefix,
            count,
            request_type,
            delta_alpha,
            delta_beta,
            ..
        } => {
            let delta = deltas(delta_alpha, delta_beta)?;
            for index in 0..*count {
                add_state(service, *request_type, &format!("{prefix}{index}"), delta).await?;
            }
            Ok(String::new())
        }
        Step::AddSession { snapshot, .. } => Ok(add_session(service, snapshot).await),
        Step::FlushState { .. } => Ok(flush_state_step(service).await),
        Step::FlushSessions { .. } => Ok(flush_sessions_step(service).await),
        Step::Load { .. } => Ok(load(service).await),
        Step::Dump { .. } => Ok(String::new()),
        Step::Select { request_type, .. } => {
            pick_model(service, *request_type).map_err(OperationError::from)
        }
        Step::Advance { millis } => Ok(advance_clock(*millis).await),
    }
}

async fn add_session(service: &AdaptivePersistence<FakeStore>, snapshot: &Snapshot) -> String {
    service.add_session_state(snapshot.clone()).await;
    String::new()
}

async fn flush_state_step(service: &AdaptivePersistence<FakeStore>) -> String {
    let _flushed = flush(service, FlushKind::State).await;
    String::new()
}

async fn flush_sessions_step(service: &AdaptivePersistence<FakeStore>) -> String {
    let _flushed = flush(service, FlushKind::Sessions).await;
    String::new()
}

async fn load(service: &AdaptivePersistence<FakeStore>) -> String {
    let _report = load_state_from_db(service).await;
    String::new()
}

async fn add_state(
    service: &AdaptivePersistence<FakeStore>,
    request_type: RequestType,
    model_name: &str,
    delta: (f64, f64),
) -> Result<(), OperationError> {
    service
        .add_state_delta(request_type, model_name, delta.0, delta.1)
        .await?;
    Ok(())
}

async fn start_step(service: &Arc<AdaptivePersistence<FakeStore>>) -> String {
    start(service);
    yield_now().await;
    yield_now().await;
    String::new()
}

async fn advance_clock(millis: u64) -> String {
    advance(Duration::from_millis(millis)).await;
    for _round in 0_i32..4_i32 {
        yield_now().await;
    }
    String::new()
}

fn deltas(alpha: &str, beta: &str) -> Result<(f64, f64), OperationError> {
    let parsed_alpha = number(alpha, "delta_alpha")?;
    let parsed_beta = number(beta, "delta_beta")?;
    Ok((parsed_alpha, parsed_beta))
}
