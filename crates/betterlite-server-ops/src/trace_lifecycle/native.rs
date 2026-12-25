use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::clickhouse::clickhouse_logging::spend_logger::ClickHouseSpendLogger;
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::trace_types::{
    SpanDetail, SpanErrorPage, SpendLogRecord, Trace, TracePage, TraceScope,
};
use betterlite_tracing::storage::trace_store::SpanErrorTarget;

use crate::trace_lifecycle::error::{ReceiverFailure, StartupFailure};
use crate::trace_lifecycle::ports::{ReceiverFactory, ReceiverHandle};
use crate::trace_lifecycle::spend_logger::{SharedStorage, SpendLoggerFactory};
use crate::tracing_routes::access::Tenant;
use crate::tracing_routes::query::TraceQueryStore;
use crate::tracing_routes::receiver::{IngestError, TraceReadError, TraceRuntime};

#[derive(Debug, thiserror::Error)]
#[error("no native ClickHouse trace store is installed, so agent tracing stays off")]
pub struct NativeStoreMissing;

impl ReceiverFailure for NativeStoreMissing {
    fn startup_failure(&self) -> StartupFailure {
        StartupFailure::Storage
    }
}

// B3867's receiver needs the native trace store and OTLP codec no task has built yet, so no value of this type exists
#[derive(Clone, Copy)]
pub enum NativeReceiver {}

// the production factories: the receiver build reports the missing store, which start warns about and answers None for
pub struct NativeReceivers;

impl ReceiverFactory for NativeReceivers {
    type Receiver = NativeReceiver;
    type Error = NativeStoreMissing;

    fn build(&self) -> Result<NativeReceiver, NativeStoreMissing> {
        Err(NativeStoreMissing)
    }
}

impl SpendLoggerFactory<NativeReceiver> for NativeReceivers {
    type Error = NativeStoreMissing;

    #[cfg_attr(test, mutants::skip)]
    fn build(
        &self,
        storage: Arc<NativeReceiver>,
    ) -> Result<ClickHouseSpendLogger<SharedStorage<NativeReceiver>>, NativeStoreMissing> {
        let &never = storage.as_ref();
        match never {}
    }

    fn lens(&self) -> LensAnalysis {
        LensAnalysis::default()
    }
}

impl ReceiverHandle for NativeReceiver {
    type Storage = Self;
    type Error = NativeStoreMissing;

    #[cfg_attr(test, mutants::skip)]
    fn storage(&self) -> Arc<Self> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    fn start(&self) -> impl Future<Output = Result<(), NativeStoreMissing>> + Send {
        ready(Err(NativeStoreMissing))
    }
}

impl ClickHouseStorage for NativeReceiver {
    type Error = NativeStoreMissing;

    #[cfg_attr(test, mutants::skip)]
    fn insert_rows(
        &self,
        _table: &str,
        _rows: &[SpendLogRecord],
    ) -> impl Future<Output = Result<(), NativeStoreMissing>> + Send {
        ready(Err(NativeStoreMissing))
    }

    #[cfg_attr(test, mutants::skip)]
    fn ensure_schema(
        &self,
        _trace_retention_days: u32,
        _spend_log_retention_days: u32,
    ) -> impl Future<Output = Result<(), NativeStoreMissing>> + Send {
        ready(Err(NativeStoreMissing))
    }
}

#[async_trait]
impl TraceRuntime for NativeReceiver {
    #[cfg_attr(test, mutants::skip)]
    async fn ingest(
        &self,
        _body: Body,
        _content_type: Option<&str>,
        _content_encoding: Option<&str>,
        _tenant: &Tenant,
    ) -> Result<usize, IngestError> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    async fn list_traces(
        &self,
        _scope: &TraceScope,
        _window: (i64, i64),
        _cursor: Option<&str>,
    ) -> Result<TracePage, TraceReadError> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    async fn get_trace(
        &self,
        _trace_id: &str,
        _scope: &TraceScope,
        _trace_ref: &str,
    ) -> Result<Option<Trace>, TraceReadError> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    async fn get_span(
        &self,
        _trace_id: &str,
        _span_id: &str,
        _scope: &TraceScope,
        _trace_ref: &str,
    ) -> Result<Option<SpanDetail>, TraceReadError> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    async fn get_span_error(
        &self,
        _target: SpanErrorTarget<'_>,
        _scope: &TraceScope,
        _cursor: Option<&str>,
    ) -> Result<Option<SpanErrorPage>, TraceReadError> {
        let &never = self;
        match never {}
    }

    #[cfg_attr(test, mutants::skip)]
    fn query_store(&self) -> Arc<dyn TraceQueryStore> {
        let &never = self;
        match never {}
    }
}
