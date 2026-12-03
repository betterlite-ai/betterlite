use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;

use crate::management_effects::fixtures::harness::parent_span;
use crate::management_effects::fixtures::journal::Journal as FixtureJournal;
use crate::management_effects::fixtures::transports::SpanHook::{Failure, Success};
use crate::management_effects::fixtures::transports::{
    RecordingSpanTransport, SentManagementSpan, SpanHook,
};
use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::mcp::submission_review::{ManagementTracing, ManagementTracingError};

// B8625's management hooks and the caller's span, recorded by the shared span transport
pub(crate) struct FixtureTracing {
    spans: RecordingSpanTransport,
    parent: LiveSpan,
    parent_enabled: AtomicBool,
}

impl FixtureTracing {
    pub(super) fn new() -> Self {
        let spans = RecordingSpanTransport {
            events: FixtureJournal::default(),
            sent: FixtureJournal::default(),
            fails: false,
        };
        Self {
            spans,
            parent: parent_span(),
            parent_enabled: AtomicBool::new(true),
        }
    }

    // the hook is the only difference between the two emissions, so both pass it here
    async fn emit(
        &self,
        hook: SpanHook,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError> {
        let outcome = match hook {
            SpanHook::Success => {
                ManagementSpanTransport::success_hook(&self.spans, payload, parent_otel_span).await
            }
            SpanHook::Failure => {
                ManagementSpanTransport::failure_hook(&self.spans, payload, parent_otel_span).await
            }
        };
        outcome.map_err(|error| ManagementTracingError::Hook(Box::new(error)))
    }

    pub(crate) fn sent(&self) -> Vec<SentManagementSpan> {
        self.spans.sent.entries()
    }

    pub(crate) fn parent(&self) -> &LiveSpan {
        &self.parent
    }
}

#[async_trait]
impl ManagementTracing for FixtureTracing {
    fn parent_span(&self, _auth: &UserAPIKeyAuth) -> Option<LiveSpan> {
        self.parent_enabled
            .load(Ordering::SeqCst)
            .then(|| self.parent.clone())
    }

    async fn emit_success(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError> {
        self.emit(Success, payload, parent_otel_span).await
    }

    async fn emit_failure(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError> {
        self.emit(Failure, payload, parent_otel_span).await
    }
}
