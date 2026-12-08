use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{
    GuardrailRequestSnapshot, LoggerEvent, SuccessCall,
};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_inference::shadow_eval_job_loading::cache::ActiveJobs;
use betterlite_server_inference::shadow_eval_job_loading::jobs::ActiveShadowEvalJob;
use betterlite_server_inference::shadow_eval_logger::logger::{ShadowEvalDeps, ShadowEvalLogger};
use betterlite_server_inference::shadow_eval_logger::traits::{
    ActiveJobSource, ShadowEvaluation, ShadowEvaluationCall, ShadowRouterAliases,
};
use betterlite_server_inference::shadow_evaluation::pipeline::FunnelRecorder;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio_util::task::TaskTracker;

use super::inputs::{Input, JobInput};
use super::support::{
    EvaluationFake, FunnelFake, JobsFake, RouterFake, SystemClock, build_runtime, failure, locked,
};

pub(crate) fn hook(input: &Input) -> HelperResult {
    let runtime = build_runtime()?;
    runtime.block_on(drive(input))
}

async fn drive(input: &Input) -> HelperResult {
    let funnel: Arc<FunnelFake> = Arc::new(FunnelFake::default());
    let funnel_port: Arc<dyn FunnelRecorder> = Arc::clone(&funnel);
    let evaluation: Arc<EvaluationFake> = Arc::new(EvaluationFake::default());
    let evaluation_port: Arc<dyn ShadowEvaluation> = Arc::clone(&evaluation);
    let jobs: Arc<dyn ActiveJobSource> = Arc::new(JobsFake {
        jobs: active_jobs(&input.jobs),
    });
    let router: Arc<dyn ShadowRouterAliases> = Arc::new(RouterFake {
        aliases: input.model_group_alias.clone().unwrap_or_default(),
    });
    let tracker = TaskTracker::new();
    let logger = ShadowEvalLogger::new(ShadowEvalDeps {
        jobs,
        funnel: funnel_port,
        router,
        evaluation: evaluation_port,
        clock: Arc::new(SystemClock),
        tasks: tracker.clone(),
    });
    seed(&logger, input);
    let call = Arc::new(SuccessCall {
        call_details: input.call_details.clone(),
        response: input.response.clone(),
        message_logging_redacted: input.message_logging_redacted,
    });
    if let Err(error) = logger.async_log_success_call(event_of(input), call).await {
        return Err(failure("LoggerError", &error.to_string()));
    }
    tracker.close();
    tracker.wait().await;
    let starts = locked(&logger.admission).job_starts.clone();
    Ok(output(&funnel, &evaluation, &starts))
}

// the seeded state stands in for the pod's counters that earlier requests already touched
fn seed(logger: &ShadowEvalLogger, input: &Input) {
    let mut state = locked(&logger.admission);
    state.in_flight = input.in_flight;
    state.job_starts = input.job_starts.clone();
}

fn event_of(input: &Input) -> Arc<LoggerEvent> {
    let snapshot = input
        .snapshot
        .as_ref()
        .and_then(|snapshot| GuardrailRequestSnapshot::capture(&snapshot.body, &snapshot.metadata));
    Arc::new(LoggerEvent {
        payload: Arc::new((*input.payload).clone()),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: snapshot.map(Arc::new),
    })
}

fn active_jobs(jobs: &[JobInput]) -> ActiveJobs {
    let mut grouped = ActiveJobs::new();
    for job in jobs {
        let key = (job.target_type.clone(), job.target_id.clone());
        grouped.entry(key).or_default().push(job.active());
    }
    grouped
}

fn output(
    funnel: &FunnelFake,
    evaluation: &EvaluationFake,
    starts: &BTreeMap<String, i64>,
) -> Value {
    let events: Vec<Value> = locked(&funnel.events)
        .iter()
        .map(|(job_id, stage)| json!([job_id, stage_name(*stage)]))
        .collect();
    let scheduled: Vec<Value> = locked(&evaluation.calls).iter().map(call_json).collect();
    json!({
        "funnel": events,
        "scheduled": scheduled,
        "job_starts": starts,
    })
}

const fn stage_name(stage: FunnelStage) -> &'static str {
    match stage {
        FunnelStage::NotSampled => "not_sampled",
        FunnelStage::Unjudgeable => "unjudgeable",
        FunnelStage::Shed => "shed",
        FunnelStage::Withheld => "withheld",
    }
}

fn call_json(call: &ShadowEvaluationCall) -> Value {
    json!({
        "job": job_json(&call.job),
        "request_id": call.request_id,
        "messages": call.messages,
        "real_text": call.real_text,
        "real_model": call.real_model,
        "real_cost": money(call.real_cost),
        "real_classifier_cost": money(call.real_classifier_cost),
        "real_cache_hit": call.real_cache_hit,
        "control_tier": call.control_tier,
        "shadow_params": call.shadow_params,
        "parent_metadata": call.parent_metadata,
    })
}

fn job_json(job: &ActiveShadowEvalJob) -> Value {
    json!({
        "id": job.id,
        "router_name": job.router_name,
        "arm_router_names": job.arm_router_names,
        "models": job.models.iter().collect::<Vec<&String>>(),
        "direction": job.direction.as_str(),
        "baseline_model": job.baseline_model,
        "shadow_percentage": job.shadow_percentage,
        "judge_model": job.judge_model,
        "max_turns": job.max_turns,
        "max_budget": job.max_budget.map(money),
        "ends_at": job.ends_at.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "attempts": job.attempts,
        "spend": money(job.spend),
    })
}

fn money(value: Decimal) -> String {
    value.normalize().to_string()
}
