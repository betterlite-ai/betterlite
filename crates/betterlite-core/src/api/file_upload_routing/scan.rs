use std::io::{BufRead, Seek};

use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::api::file_batch_guardrails::hook::GuardrailsOnlyPreCall;
use crate::api::file_batch_guardrails::records::{BatchRejection, BatchScanResult};
use crate::api::file_batch_rewrite::error::ScanFileError;
use crate::api::file_batch_rewrite::scan::{BatchScanCall, ScanFile, scan_batch_input_file};
use crate::api::file_batch_rewrite::spool::Spool;
use crate::api::file_storage_service::service::invalid_request;

const PASSTHROUGH_GUARDED: &str = "Batch guardrails cannot scan native Vertex batch rows, so a `passthrough` upload is refused when the key, team, or request has pre-call guardrails configured. The file was not forwarded to the provider.";

// what _scan_batch_upload checks before it reads a record; guarded is has_pre_call_guardrails(request_metadata)
#[derive(Debug, Clone, Copy)]
pub struct ScanGate<'request> {
    pub purpose: &'request str,
    pub passthrough: bool,
    pub guarded: bool,
}

#[derive(Debug, Error)]
pub enum ScanUploadError<Raised> {
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    // B1023's public refusal or the nothing-to-submit 400, both raised as HTTPException(400)
    #[error(transparent)]
    Rejected(#[from] BatchRejection),
    // the exception a guardrail raised, carried unchanged for the route to answer
    #[error("a pre-call guardrail raised while it scanned the batch input file")]
    Raised(Raised),
    #[error(transparent)]
    Scan(#[from] ScanFileError),
}

// _scan_batch_upload: a stream batch upload with pre-call guardrails is scanned, bytes and other purposes are not
pub async fn scan_batch_upload<Source, Hook>(
    gate: ScanGate<'_>,
    stream: Option<BatchScanCall<'_, Source, Hook>>,
) -> Result<Option<BatchScanResult<Spool>>, ScanUploadError<Hook::Failure>>
where
    Source: BufRead + Seek + Send + 'static,
    Hook: GuardrailsOnlyPreCall,
{
    let Some(call) = stream.filter(|_| gate.purpose == "batch" && gate.guarded) else {
        return Ok(None);
    };
    if gate.passthrough {
        let refusal = invalid_request(PASSTHROUGH_GUARDED.to_owned(), "passthrough");
        return Err(ScanUploadError::Proxy(Box::new(refusal)));
    }
    match scan_batch_input_file(call).await? {
        ScanFile::Scanned(outcome)
            if !outcome.changes.is_empty() && outcome.submitted_records() == 0 =>
        {
            Err(ScanUploadError::Rejected(BatchRejection::NothingToSubmit))
        }
        ScanFile::Scanned(outcome) => Ok(Some(outcome)),
        ScanFile::Rejected(failure) => {
            Err(ScanUploadError::Rejected(BatchRejection::Failure(failure)))
        }
        ScanFile::Raised(raised) => Err(ScanUploadError::Raised(raised)),
    }
}
