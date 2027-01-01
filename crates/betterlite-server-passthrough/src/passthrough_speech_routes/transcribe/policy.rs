use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_core::api::request_body::JsonObject;
use betterlite_transcribe::policy::admin_gate::transcribe_admin_only_refusal;
use betterlite_transcribe::policy::eligibility::unpriceable_request_reason;
use betterlite_transcribe::policy::ownership::{
    transcribe_job_access_refusal, transcribe_owned_start_request,
};
use betterlite_transcribe::policy::storage::{
    transcribe_media_buckets, transcribe_storage_refusal,
};
use serde::Serialize;

use crate::passthrough_common_routes::helpers::{RouteResult, detail_response};
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_speech_routes::SpeechRouteDeps;
use crate::passthrough_speech_routes::ports::TRANSCRIBE_MEDIA_BUCKETS;

use super::{TranscribeCall, refusal_response};

// transcribe_passthrough_logging_handler's TRANSCRIBE_PRICED_OPERATION and TRANSCRIBE_OWNED_JOB_OPERATIONS
const PRICED_OPERATION: &str = "StartTranscriptionJob";
const OWNED_JOB_OPERATIONS: [&str; 2] = ["GetTranscriptionJob", "DeleteTranscriptionJob"];
const SERIALIZE_FAILED: &str = "the Transcribe request body could not be serialized";

// the body text the signer signs, and the same body as the custom-body state value
pub(super) struct PolicyBody {
    pub(super) text: String,
    pub(super) custom: JsonObject,
}

// B3644's policies in LiteLLM's order: unpriceable, admin-only, then the start or job-access checks
pub(super) async fn policy_body(
    call: TranscribeCall<'_>,
    deps: &SpeechRouteDeps,
) -> RouteResult<PolicyBody> {
    let data_text = serialized(call.body)?;
    let rate = deps.rates.cost_per_second();
    if let Some(reason) = unpriceable_request_reason(call.operation, &data_text, rate) {
        return Err(Box::new(detail_response(StatusCode::BAD_REQUEST, &reason)));
    }
    let principal = Some(call.caller.principal);
    if let Some(refusal) = transcribe_admin_only_refusal(call.operation, principal) {
        return Err(Box::new(refusal_response(&refusal)));
    }
    if call.operation == PRICED_OPERATION {
        return owned_start(&data_text, call, deps);
    }
    if OWNED_JOB_OPERATIONS.contains(&call.operation) {
        job_access(call, deps).await?;
    }
    Ok(PolicyBody {
        text: data_text,
        custom: call.body.clone(),
    })
}

// the bucket check, then the owner tag; the tagged body is what is signed and logged from here on
fn owned_start(
    data_text: &str,
    call: TranscribeCall<'_>,
    deps: &SpeechRouteDeps,
) -> RouteResult<PolicyBody> {
    let principal = Some(call.caller.principal);
    let stored = BTreeMap::from([(
        TRANSCRIBE_MEDIA_BUCKETS,
        deps.settings.transcribe_media_buckets(),
    )]);
    let buckets = transcribe_media_buckets(&serialized(&stored)?);
    if let Some(refusal) = transcribe_storage_refusal(data_text, buckets.as_ref(), principal) {
        return Err(Box::new(refusal_response(&refusal)));
    }
    let owned = transcribe_owned_start_request(data_text, principal)
        .map_err(|refusal| Box::new(refusal_response(&refusal)))?;
    let text = serialized(&owned)?;
    let custom = serde_json::from_str::<JsonObject>(&text).map_err(|error| {
        tracing::error!(error = %error, "the owner-tagged Transcribe body is not a JSON object");
        Box::new(internal_error(SERIALIZE_FAILED))
    })?;
    Ok(PolicyBody { text, custom })
}

// LiteLLM passes data.get("TranscriptionJobName"), so a missing member is the JSON null
async fn job_access(call: TranscribeCall<'_>, deps: &SpeechRouteDeps) -> RouteResult<()> {
    let job_name = call
        .body
        .get("TranscriptionJobName")
        .map_or_else(|| Ok("null".to_owned()), serde_json::to_string)
        .map_err(|error| {
            tracing::error!(error = %error, "the Transcribe job name could not be serialized");
            Box::new(internal_error(SERIALIZE_FAILED))
        })?;
    let lookup = deps.lookups.job_lookup(call.region);
    let principal = Some(call.caller.principal);
    if let Some(refusal) =
        transcribe_job_access_refusal(&job_name, principal, lookup.as_ref()).await
    {
        return Err(Box::new(refusal_response(&refusal)));
    }
    Ok(())
}

fn serialized<T>(value: &T) -> RouteResult<String>
where
    T: Serialize + ?Sized,
{
    serde_json::to_string(value).map_err(|error| {
        tracing::error!(error = %error, "a Transcribe policy input could not be serialized");
        Box::new(internal_error(SERIALIZE_FAILED))
    })
}
