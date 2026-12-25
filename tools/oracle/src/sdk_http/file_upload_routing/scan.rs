use std::io::Cursor;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_batch_rewrite::body::UploadBody;
use betterlite_core::api::file_batch_rewrite::scan::BatchScanCall;
use betterlite_core::api::file_batch_rewrite::spool::Spool;
use betterlite_core::api::file_upload_routing::scan::{
    ScanGate, ScanUploadError, scan_batch_upload,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_openai::files::records::CreatePurpose;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::proxy_logging::ports::batch::{
    BatchHookError, GuardrailsOnlyPreCallAdapter, GuardrailsOnlyPreCallPort,
};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::answer::raised;
use super::{RouteFailure, ScanStep, StepOutcome};
use crate::sdk_http::error::SdkHttpError;

// a proxy whose pre-call guardrails, when it has any, let every record through
struct CaseGuardrails {
    guarded: bool,
}

impl GuardrailsOnlyPreCallPort for CaseGuardrails {
    fn has_pre_call_guardrails(&self) -> bool {
        self.guarded
    }

    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        data: JsonMap,
        _call_type: CallType,
        _guardrails_only: bool,
    ) -> BoxFuture<'call, Result<JsonMap, BatchHookError>> {
        Box::pin(async move { Ok(data) })
    }
}

// _scan_batch_upload over the step's file; a bytes upload never reaches the scan
pub(super) async fn scan(
    step: &ScanStep,
    key: &UserAPIKeyAuth,
) -> Result<StepOutcome, SdkHttpError> {
    let routes =
        RouteCatalog::parse(CATALOG).map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
    let (metadata, tasks) = (IndexMap::new(), TaskTracker::new());
    let hook = GuardrailsOnlyPreCallAdapter {
        port: Arc::new(CaseGuardrails {
            guarded: step.guarded.0,
        }),
    };
    let gate = ScanGate {
        purpose: CreatePurpose::from(step.purpose).wire_name(),
        passthrough: step.passthrough.0,
        guarded: hook.has_pre_call_guardrails(),
    };
    let call = BatchScanCall {
        file_source: UploadBody::new(Cursor::new(step.content.clone().into_bytes())),
        request_metadata: &metadata,
        user_api_key_dict: key,
        routes: &routes,
        proxy_logging_obj: &hook,
        tasks: &tasks,
        redactions: Spool::default(),
    };
    let scanned = scan_batch_upload(gate, step.stream.0.then_some(call)).await;
    Ok(StepOutcome {
        file_id: None,
        error: scanned.err().map(failure),
    })
}

fn failure(error: ScanUploadError<BatchHookError>) -> RouteFailure {
    match error {
        ScanUploadError::Proxy(exception) => raised(&exception),
        ScanUploadError::Rejected(_) | ScanUploadError::Raised(_) | ScanUploadError::Scan(_) => {
            RouteFailure {
                status: None,
                message: error.to_string(),
                error_type: None,
                param: None,
            }
        }
    }
}
