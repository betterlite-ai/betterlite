use crate::tracing_routes::access::Tenant;
use crate::tracing_routes::query::{QueryRunError, QueryScope, TraceQueryStore};
use crate::tracing_routes::receiver::{IngestError, TraceReadError, TraceRuntime};
use async_trait::async_trait;
use axum::body::Body;
use betterlite_logging::trace_types::{SpanDetail, SpanErrorPage, Trace, TracePage, TraceScope};
use betterlite_tracing::storage::trace_store::SpanErrorTarget;
use secrecy::SecretString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) const QUERY_ANSWER: &str = r#"{"rows":[]}"#;

#[derive(Default)]
pub(crate) struct RecordedQueries {
    pub(crate) sql: Mutex<Vec<String>>,
}

#[async_trait]
impl TraceQueryStore for RecordedQueries {
    async fn query_sql(
        &self,
        sql: &str,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        let mut seen = self.sql.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(sql.to_owned());
        Ok(QUERY_ANSWER.to_owned())
    }

    async fn query_help(
        &self,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        Ok(QUERY_ANSWER.to_owned())
    }
}

// a working receiver the lifespan would start, so the test sees what the routes hand it
#[derive(Default)]
pub struct CountingReceiver {
    pub(crate) ingests: AtomicUsize,
    pub(crate) traces: Mutex<Vec<String>>,
    pub(crate) queries: Arc<RecordedQueries>,
}

#[async_trait]
impl TraceRuntime for CountingReceiver {
    async fn ingest(
        &self,
        _body: Body,
        _content_type: Option<&str>,
        _content_encoding: Option<&str>,
        _tenant: &Tenant,
    ) -> Result<usize, IngestError> {
        self.ingests.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn list_traces(
        &self,
        _scope: &TraceScope,
        _window: (i64, i64),
        _cursor: Option<&str>,
    ) -> Result<TracePage, TraceReadError> {
        Ok(TracePage {
            data: Vec::new(),
            next_cursor: None,
        })
    }

    async fn get_trace(
        &self,
        trace_id: &str,
        _scope: &TraceScope,
        _trace_ref: &str,
    ) -> Result<Option<Trace>, TraceReadError> {
        let mut seen = self.traces.lock().unwrap_or_else(PoisonError::into_inner);
        seen.push(trace_id.to_owned());
        Ok(None)
    }

    async fn get_span(
        &self,
        _: &str,
        _: &str,
        _: &TraceScope,
        _: &str,
    ) -> Result<Option<SpanDetail>, TraceReadError> {
        Ok(None)
    }

    async fn get_span_error(
        &self,
        _target: SpanErrorTarget<'_>,
        _scope: &TraceScope,
        _cursor: Option<&str>,
    ) -> Result<Option<SpanErrorPage>, TraceReadError> {
        Ok(None)
    }

    fn query_store(&self) -> Arc<dyn TraceQueryStore> {
        Arc::<RecordedQueries>::clone(&self.queries)
    }
}
