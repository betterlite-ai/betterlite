use std::sync::Arc;

use axum::Router;

use super::activity;
use super::activity::store::ActivityState;
use super::capture_route;
use super::capture_route::handler::CaptureRateHandle;
use super::diagnostics;
use super::diagnostics::state::DiagnosticsState;
use super::estimates::router::{self as estimates_router, EstimatesState};
use super::global_report;
use super::global_report::store::GlobalReportHandle;
use super::log_list;
use super::log_list::LogListState;
use super::log_payload;
use super::log_payload::LogPayloadState;
use super::log_results;
use super::log_results::LogResultsState;
use super::reports;
use super::reports::store::ScopedReportHandle;
use super::sessions;
use super::sessions::SessionsState;
use super::tag_reports;
use super::tag_reports::store::TagReportHandle;
use super::totals;
use super::totals::prometheus::DailySpendSource;
use super::totals::state::TotalsState;

pub struct SpendRouteHandles<S> {
    pub activity: ActivityState,
    pub diagnostics: DiagnosticsState,
    pub tag_reports: TagReportHandle,
    pub totals: TotalsState<S>,
    pub estimates: Arc<EstimatesState>,
    pub reports: ScopedReportHandle,
    pub global_report: GlobalReportHandle,
    pub log_payload: LogPayloadState,
    pub log_results: LogResultsState,
    pub sessions: SessionsState,
    pub log_list: LogListState,
    pub capture: CaptureRateHandle,
}

// proxy_server.py includes spend_management_router once; B8662 proves each spend route over HTTP.
#[cfg_attr(test, mutants::skip)]
pub fn routes<S>(handles: SpendRouteHandles<S>) -> Router
where
    S: DailySpendSource + 'static,
{
    activity::routes(handles.activity)
        .merge(diagnostics::routes(handles.diagnostics))
        .merge(tag_reports::routes(handles.tag_reports))
        .merge(totals::routes(handles.totals))
        .merge(estimates_router::routes(handles.estimates))
        .merge(reports::routes(handles.reports))
        .merge(global_report::routes(handles.global_report))
        .merge(log_routes(
            handles.log_payload,
            handles.log_results,
            handles.sessions,
            handles.log_list,
            handles.capture,
        ))
}

// The log and billing reads share the same registration whether the app
// supplies the report handles too or mounts only these reads.
pub(crate) fn log_routes(
    payload: LogPayloadState,
    results: LogResultsState,
    session: SessionsState,
    list: LogListState,
    capture: CaptureRateHandle,
) -> Router {
    log_payload::routes(payload)
        .merge(log_results::routes(results))
        .merge(sessions::routes(session))
        .merge(log_list::routes(list))
        .merge(capture_route::routes(capture))
}
