use betterlite_core::api::responses_tool_namespaces::values::has_value;
use betterlite_core::shadow_evidence::routing::{classifier_cost, decision, routed_tier};
use betterlite_core::shadow_requests::Object;
use betterlite_core::shadow_requests::guardrails::post_guardrail_kwargs;
use betterlite_core::shadow_requests::sample::judgeable_sample;
use betterlite_core::shadow_requests::surfaces::{SurfaceOps, surface_ops};
use betterlite_db::shadow_tables::rows::FunnelStage;
use betterlite_logging::callback_logger::event::{
    GuardrailRequestSnapshot, LoggerEvent, SuccessCall,
};
use betterlite_logging::fields::payload::records::StandardLoggingMetadata;
use betterlite_logging::guardrail_snapshot::request_mutating_guardrail_ran;
use betterlite_logging::spend_metadata::merged_spend_metadata;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::admission::lock;
use super::error::ShadowEvalError;
use super::logger::ShadowEvalLogger;
use crate::shadow_eval_job_loading::cache::ActiveJobs;
use crate::shadow_eval_job_loading::jobs::ActiveShadowEvalJob;
use crate::shadow_eval_job_loading::sampling::{RequestAdmission, sampled_jobs};

const INTERNAL_CALL_ORIGIN: &str = "internal_call_origin";
const LITELLM_PARAMS: &str = "litellm_params";

// What the gates of steps 1 to 3 let through: the request metadata everything later reads, the kwargs
// the sample is normalized from, and the surface ops that say how
pub(super) struct Gated {
    pub(super) request_metadata: IndexMap<String, Json>,
    pub(super) sample_kwargs: Object,
    pub(super) ops: &'static SurfaceOps,
}

// Everything step 8 hands to one pipeline, collected once per sampled request
pub(super) struct Sample {
    pub(super) jobs: Vec<ActiveShadowEvalJob>,
    pub(super) messages: Vec<Json>,
    pub(super) shadow_params: IndexMap<String, Json>,
    pub(super) real_text: String,
    pub(super) control_tier: Option<String>,
    pub(super) real_cost: Decimal,
    pub(super) real_classifier_cost: Decimal,
    pub(super) real_cache_hit: bool,
    pub(super) real_model: String,
    pub(super) request_id: String,
    pub(super) parent_metadata: IndexMap<String, Json>,
}

// async_log_success_event's body before the job read: an internal sub-call, a redacted request, a
// request with no identity or id, and an unknown call type all end here without touching the database
pub(super) fn gated(
    event: &LoggerEvent,
    call: &SuccessCall,
) -> Result<Option<Gated>, ShadowEvalError> {
    let request_metadata = request_metadata(&call.call_details)?;
    if internal_call(&request_metadata) || call.message_logging_redacted {
        return Ok(None);
    }
    if targets(&event.payload.metadata).is_empty() || event.payload.id.is_empty() {
        return Ok(None);
    }
    let Some(ops) = surface_ops(&event.payload.call_type) else {
        return Ok(None);
    };
    let snapshot = event.guardrail_snapshot.as_deref();
    let Some(sample_kwargs) = sample_kwargs(call, &request_metadata, ops, snapshot) else {
        return Ok(None);
    };
    Ok(Some(Gated {
        request_metadata,
        sample_kwargs,
        ops,
    }))
}

// get_litellm_metadata_from_kwargs: litellm_metadata merged over metadata, both under litellm_params
fn request_metadata(
    call_details: &IndexMap<String, Json>,
) -> Result<IndexMap<String, Json>, ShadowEvalError> {
    match call_details.get(LITELLM_PARAMS) {
        Some(Json::Object(params)) => Ok(merged_spend_metadata(params)?),
        Some(Json::Null) | None => Ok(IndexMap::new()),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(ShadowEvalError::LitellmParamsShape)
        }
    }
}

fn internal_call(request_metadata: &IndexMap<String, Json>) -> bool {
    match request_metadata.get(INTERNAL_CALL_ORIGIN) {
        Some(origin) => has_value(origin),
        None => false,
    }
}

// each identity the request resolved to is a candidate target, a JWT request carrying only team and user
fn targets(metadata: &StandardLoggingMetadata) -> Vec<(&'static str, &str)> {
    let candidates = [
        ("key", metadata.user_api_key_hash.as_deref()),
        ("team", metadata.user_api_key_team_id.as_deref()),
        ("user", metadata.user_api_key_user_id.as_deref()),
    ];
    let mut found = Vec::new();
    for (kind, value) in candidates {
        if let Some(id) = value
            && !id.is_empty()
        {
            found.push((kind, id));
        }
    }
    found
}

// a mutating guardrail may have rewritten the request after the logged kwargs were taken, so the sample
// is rebuilt from the snapshot; the chat surface has no wire body to rebuild from and keeps the kwargs
fn sample_kwargs(
    call: &SuccessCall,
    request_metadata: &IndexMap<String, Json>,
    ops: &SurfaceOps,
    snapshot: Option<&GuardrailRequestSnapshot>,
) -> Option<Object> {
    if ops.wire_params && request_mutating_guardrail_ran(request_metadata) {
        return post_guardrail_kwargs(&call.call_details, request_metadata, ops.surface, snapshot);
    }
    Some(call.call_details.clone())
}

fn candidates<'jobs>(
    jobs: &'jobs ActiveJobs,
    targets: &[(&'static str, &str)],
) -> Vec<&'jobs ActiveShadowEvalJob> {
    let mut found = Vec::new();
    for (kind, id) in targets {
        let key = ((*kind).to_owned(), (*id).to_owned());
        if let Some(group) = jobs.get(&key) {
            found.extend(group);
        }
    }
    found
}

// _direction_admits reads the router that served the request out of the routing decision
fn router_model_name(routing_decision: &IndexMap<String, Json>) -> Option<&str> {
    match routing_decision.get("router_model_name") {
        Some(Json::Text(name)) => Some(name.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

impl ShadowEvalLogger {
    // steps 4 to 7: the job read with its refill reset, the valves and dice roll, the sample and the
    // control values. Any failure already ended the hook in the gates above.
    pub(super) async fn sample(
        &self,
        event: &LoggerEvent,
        call: &SuccessCall,
        gated: &Gated,
    ) -> Option<Sample> {
        let jobs = self.eligible(event, gated).await;
        if jobs.is_empty() {
            return None;
        }
        self.judgeable(event, call, gated, jobs).await
    }

    async fn eligible(&self, event: &LoggerEvent, gated: &Gated) -> Vec<ActiveShadowEvalJob> {
        let now = self.clock.now();
        let loaded = self.jobs.read_jobs(now).await;
        if loaded.refilled {
            lock(&self.admission).job_starts.clear();
        }
        let candidate_jobs = candidates(&loaded.jobs, &targets(&event.payload.metadata));
        let starts = lock(&self.admission).job_starts.clone();
        let aliases = self.router.model_group_aliases();
        let metadata = Json::Object(gated.request_metadata.clone());
        let routing_decision = decision(&metadata);
        let request = RequestAdmission {
            routed_by: router_model_name(&routing_decision),
            model_group: event.payload.model_group.as_deref().unwrap_or(""),
            request_id: &event.payload.id,
        };
        let sampled = sampled_jobs(&candidate_jobs, &request, &starts, &aliases, now);
        for job_id in &sampled.not_sampled {
            self.funnel.record(job_id, FunnelStage::NotSampled);
        }
        sampled.eligible.into_iter().cloned().collect()
    }

    async fn judgeable(
        &self,
        event: &LoggerEvent,
        call: &SuccessCall,
        gated: &Gated,
        jobs: Vec<ActiveShadowEvalJob>,
    ) -> Option<Sample> {
        let Some((messages, shadow_params, real_text)) = judgeable_sample(
            gated.ops,
            &gated.sample_kwargs,
            &event.payload.model_parameters,
            &call.response,
        )
        .await
        else {
            for job in &jobs {
                self.funnel.record(&job.id, FunnelStage::Unjudgeable);
            }
            return None;
        };
        let metadata = Json::Object(gated.request_metadata.clone());
        Some(Sample {
            jobs,
            messages: messages.into_iter().map(Json::Object).collect(),
            shadow_params,
            real_text,
            control_tier: routed_tier(&metadata),
            real_cost: event.payload.response_cost,
            real_classifier_cost: classifier_cost(&metadata),
            real_cache_hit: event.payload.cache_hit == Some(true),
            real_model: event.payload.model.clone(),
            request_id: event.payload.id.clone(),
            parent_metadata: gated.request_metadata.clone(),
        })
    }
}
