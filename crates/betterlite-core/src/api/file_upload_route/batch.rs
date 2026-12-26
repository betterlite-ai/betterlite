use crate::api::file_batch_guardrails::hook::GuardrailsOnlyPreCall;
use crate::api::file_batch_guardrails::records::BatchGuardrailReport;
use crate::api::file_batch_rewrite::body::UploadBody;
use crate::api::file_batch_rewrite::error::RewriteError;
use crate::api::file_batch_rewrite::rewrite::rewrite_batch_input_file;
use crate::api::file_batch_rewrite::scan::BatchScanCall;
use crate::api::file_batch_rewrite::spool::{Spool, SpoolError};
use crate::api::file_upload_routing::first_record::{first_stream_record, record_model};
use crate::api::file_upload_routing::scan::{ScanGate, ScanUploadError, scan_batch_upload};
use crate::routes::RouteMetadataError;
use crate::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::call_helpers::metadata::{
    MetadataMap, MetadataSlots, get_or_create_metadata_bucket,
};
use betterlite_openai::files::records::FileUpload;
use std::io::Cursor;
use thiserror::Error;
use tokio_util::task::TaskTracker;

#[derive(Debug, Error)]
pub enum Failure<Raised> {
    #[error(transparent)]
    Routes(#[from] RouteMetadataError),
    #[error(transparent)]
    Scan(#[from] ScanUploadError<Raised>),
    #[error(transparent)]
    Rewrite(#[from] RewriteError),
    #[error(transparent)]
    Read(#[from] SpoolError),
    #[error(transparent)]
    Report(#[from] serde_json::Error),
}

#[derive(Default)]
pub struct Scan {
    pub report: Option<BatchGuardrailReport>,
    pub(super) spools: Vec<Spool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        for spool in &self.spools {
            spool.close();
        }
    }
}
pub struct Context<'call, Hook> {
    pub key: &'call UserAPIKeyAuth,
    pub gate: ScanGate<'call>,
    pub hook: &'call Hook,
    pub tasks: &'call TaskTracker,
}

impl<Hook: GuardrailsOnlyPreCall> Context<'_, Hook> {
    pub async fn scan(
        &self,
        file: &mut FileUpload,
        slots: &mut MetadataSlots,
    ) -> Result<Scan, Failure<Hook::Failure>> {
        let mut owned = Scan::default();
        let routes = RouteCatalog::parse(CATALOG)?;
        let source = UploadBody::new(Cursor::new(file.data.clone()));
        let empty = MetadataMap::new();
        let first = slots.metadata.as_ref().filter(|map| !map.is_empty());
        let metadata = first.or(slots.litellm_metadata.as_ref()).unwrap_or(&empty);
        let call = BatchScanCall {
            file_source: source.clone(),
            request_metadata: metadata,
            user_api_key_dict: self.key,
            routes: &routes,
            proxy_logging_obj: self.hook,
            tasks: self.tasks,
            redactions: Spool::default(),
        };
        let scanned = scan_batch_upload(self.gate, Some(call)).await?;
        let Some(result) = scanned.filter(|batch| !batch.changes.is_empty()) else {
            return Ok(owned);
        };
        owned.spools.push(result.redactions.clone());
        let report = result.report();
        let value = serde_json::from_slice(&serde_json::to_vec(&report)?)?;
        let (_, bucket) = get_or_create_metadata_bucket(slots);
        bucket.insert("batch_guardrail".to_owned(), value);
        let name = file.filename.as_deref().unwrap_or_default();
        tracing::warn!(
            "batch guardrails changed {} of {} records in {name}: {}",
            result.changes.len(),
            result.scanned_records,
            result.summary()
        );
        let rewrite =
            rewrite_batch_input_file(&source, &result, self.tasks, Spool::default()).await?;
        owned.spools.push(rewrite.clone());
        file.data = rewrite.read_to_end(self.tasks).await?;
        owned.report = Some(report);
        Ok(owned)
    }
}

#[must_use]
pub fn first_model(bytes: &[u8]) -> Option<String> {
    let first = first_stream_record(&mut Cursor::new(bytes))?;
    let text = record_model(first.as_object()?)?.as_text()?;
    Some(text.replaced(char::REPLACEMENT_CHARACTER))
}
