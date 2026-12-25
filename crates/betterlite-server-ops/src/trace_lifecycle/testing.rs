#![cfg(any(test, feature = "testing"))]

use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::Body;
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::trace_types::{
    SpanDetail, SpanErrorPage, SpendLogRecord, Trace, TracePage, TraceScope,
};
use betterlite_tracing::storage::trace_store::SpanErrorTarget;
use secrecy::SecretString;

use crate::trace_lifecycle::error::{ReceiverFailure, StartupFailure};
use crate::trace_lifecycle::ports::{ReceiverFactory, ReceiverHandle};
use crate::tracing_routes::access::Tenant;
use crate::tracing_routes::query::{QueryRunError, QueryScope, TraceQueryStore};
use crate::tracing_routes::receiver::{IngestError, TraceReadError, TraceRuntime};

const NO_ROWS: &str = r#"{"rows":[]}"#;

// rows the spend logger flushes go nowhere, so a lifespan test needs no ClickHouse
#[derive(Default)]
pub struct DiscardedRows;

impl ClickHouseStorage for DiscardedRows {
    type Error = Infallible;

    fn insert_rows(
        &self,
        _table: &str,
        _rows: &[SpendLogRecord],
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        ready(Ok(()))
    }

    fn ensure_schema(
        &self,
        _trace_retention_days: u32,
        _spend_log_retention_days: u32,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        ready(Ok(()))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the empty trace receiver never fails to start")]
pub struct EmptyReceiverFailure;

impl ReceiverFailure for EmptyReceiverFailure {
    fn startup_failure(&self) -> StartupFailure {
        StartupFailure::Unexpected
    }
}

// a working receiver with no store: it starts, keeps no span and answers every read empty
#[derive(Default)]
pub struct EmptyReceiver {
    storage: Arc<DiscardedRows>,
    // the trace ids the routes asked for, so a test sees a read reach the receiver it handed over
    pub asked: Mutex<Vec<String>>,
}

pub struct EmptyReceivers;

impl ReceiverFactory for EmptyReceivers {
    type Receiver = EmptyReceiver;
    type Error = EmptyReceiverFailure;

    fn build(&self) -> Result<EmptyReceiver, EmptyReceiverFailure> {
        Ok(EmptyReceiver::default())
    }
}

impl ReceiverHandle for EmptyReceiver {
    type Storage = DiscardedRows;
    type Error = EmptyReceiverFailure;

    fn storage(&self) -> Arc<DiscardedRows> {
        Arc::clone(&self.storage)
    }

    fn start(&self) -> impl Future<Output = Result<(), EmptyReceiverFailure>> + Send {
        ready(Ok(()))
    }
}

#[async_trait]
impl TraceRuntime for EmptyReceiver {
    async fn ingest(
        &self,
        _body: Body,
        _content_type: Option<&str>,
        _content_encoding: Option<&str>,
        _tenant: &Tenant,
    ) -> Result<usize, IngestError> {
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
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        asked.push(trace_id.to_owned());
        Ok(None)
    }

    // a span lives in a trace, and this receiver keeps none, so the read answers through the trace lookup
    async fn get_span(
        &self,
        trace_id: &str,
        _span_id: &str,
        scope: &TraceScope,
        trace_ref: &str,
    ) -> Result<Option<SpanDetail>, TraceReadError> {
        let trace = self.get_trace(trace_id, scope, trace_ref).await?;
        Ok(trace.and(None))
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
        Arc::new(NoQueryRows)
    }
}

struct NoQueryRows;

#[async_trait]
impl TraceQueryStore for NoQueryRows {
    async fn query_sql(
        &self,
        _sql: &str,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        Ok(NO_ROWS.to_owned())
    }

    async fn query_help(
        &self,
        _scope: &QueryScope,
        _secret: &SecretString,
    ) -> Result<String, QueryRunError> {
        Ok(NO_ROWS.to_owned())
    }
}
