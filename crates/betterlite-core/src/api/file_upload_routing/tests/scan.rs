#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Cursor;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use indexmap::IndexMap;
use rstest::rstest;
use tokio_util::task::TaskTracker;

use crate::api::file_batch_guardrails::hook::{
    GuardrailsOnlyPreCall, PreCallInput, RaisedGuardrail,
};
use crate::api::file_batch_guardrails::record_json::RecordObject;
use crate::api::file_batch_guardrails::records::BatchRejection;
use crate::api::file_batch_rewrite::body::UploadBody;
use crate::api::file_batch_rewrite::scan::BatchScanCall;
use crate::api::file_batch_rewrite::spool::Spool;
use crate::api::file_upload_routing::scan::{ScanGate, ScanUploadError, scan_batch_upload};
use crate::routes::catalog::{CATALOG, RouteCatalog};

const ROWS: &str = "{\"custom_id\":\"a\",\"method\":\"POST\",\"url\":\"/v1/chat/completions\",\"body\":{\"model\":\"m\",\"messages\":[]}}\n";

// a guardrail verdict that blocked the record's content
#[derive(Debug)]
struct Blocked;

impl RaisedGuardrail for Blocked {
    fn blocked_content(&self) -> Option<bool> {
        Some(true)
    }

    fn has_cause(&self) -> bool {
        false
    }

    fn is_intervention(&self) -> bool {
        true
    }

    fn guardrail_name(&self) -> Option<&str> {
        Some("blocker")
    }

    fn detail_guardrail_name(&self) -> Option<&str> {
        None
    }
}

// passes every record through unchanged, or blocks every one
struct Guard {
    blocks: bool,
}

#[async_trait]
impl GuardrailsOnlyPreCall for Guard {
    type Failure = Blocked;

    async fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<RecordObject, Blocked> {
        if self.blocks {
            return Err(Blocked);
        }
        Ok(input.data)
    }
}

async fn scan(
    gate: ScanGate<'_>,
    stream: bool,
    hook: Guard,
) -> Result<Option<usize>, ScanUploadError<Blocked>> {
    let metadata = IndexMap::new();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let routes = RouteCatalog::parse(CATALOG).unwrap();
    let tasks = TaskTracker::new();
    let call = BatchScanCall {
        file_source: UploadBody::new(Cursor::new(ROWS.as_bytes().to_vec())),
        request_metadata: &metadata,
        user_api_key_dict: &key,
        routes: &routes,
        proxy_logging_obj: &hook,
        tasks: &tasks,
        redactions: Spool::default(),
    };
    let scanned = scan_batch_upload(gate, stream.then_some(call)).await?;
    Ok(scanned.map(|result| result.scanned_records))
}

#[rstest]
#[case::not_a_batch(ScanGate { purpose: "assistants", passthrough: true, guarded: true }, true)]
#[case::bytes_are_not_scanned(ScanGate { purpose: "batch", passthrough: true, guarded: true }, false)]
#[case::no_pre_call_guardrails(ScanGate { purpose: "batch", passthrough: true, guarded: false }, true)]
#[tokio::test]
async fn skips_uploads_with_nothing_to_scan(#[case] gate: ScanGate<'static>, #[case] stream: bool) {
    assert_eq!(
        scan(gate, stream, Guard { blocks: true }).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn a_guarded_passthrough_stream_is_refused_unscanned() {
    let gate = ScanGate {
        purpose: "batch",
        passthrough: true,
        guarded: true,
    };
    let Err(ScanUploadError::Proxy(refusal)) = scan(gate, true, Guard { blocks: true }).await
    else {
        panic!("the passthrough upload is refused");
    };
    assert_eq!(
        refusal.message,
        "Batch guardrails cannot scan native Vertex batch rows, so a `passthrough` upload is refused when the key, team, or request has pre-call guardrails configured. The file was not forwarded to the provider."
    );
    assert_eq!(
        (refusal.param.as_deref(), refusal.code.as_str()),
        (Some("passthrough"), "400")
    );
}

#[tokio::test]
async fn a_scan_that_drops_every_record_has_nothing_to_submit() {
    let gate = ScanGate {
        purpose: "batch",
        passthrough: false,
        guarded: true,
    };
    let error = scan(gate, true, Guard { blocks: true }).await.unwrap_err();
    assert!(matches!(
        error,
        ScanUploadError::Rejected(BatchRejection::NothingToSubmit)
    ));
    assert_eq!(
        error.to_string(),
        "Every record in the batch input file was blocked by a guardrail, so there is nothing left to submit"
    );
}

#[tokio::test]
async fn a_clean_scan_reports_its_records() {
    let gate = ScanGate {
        purpose: "batch",
        passthrough: false,
        guarded: true,
    };
    assert_eq!(
        scan(gate, true, Guard { blocks: false }).await.unwrap(),
        Some(1)
    );
}
