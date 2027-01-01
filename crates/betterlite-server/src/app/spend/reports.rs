use std::sync::Arc;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;

use super::billing::capture_handle;
use crate::spend::activity::deployments::activity_state;
use crate::spend::diagnostics::state::production_state;
use crate::spend::estimates::router::EstimatesState;
use crate::spend::global_report::store::{GlobalReportStore, PostgresGlobalReportStore};
use crate::spend::log_list::store::{LogListStore, PostgresLogList};
use crate::spend::log_list::{LogListState, scope::LogListScope};
use crate::spend::log_payload::{
    LogPayloadState, cold_storage::ColdStorageHandler, ports::ActiveLoggers,
    registry_loggers::RegistryLoggers,
};
use crate::spend::log_results::store::{LogResultsStore, PostgresLogResults};
use crate::spend::log_results::{LogResultsState, session::SessionAggregateReader};
use crate::spend::reports::store::{PostgresScopedReportStore, ScopedReportStore};
use crate::spend::sessions::{
    SessionsState, expansion::SessionTeamScope, ports::SessionsStore, store::PostgresSessions,
};
use crate::spend::spend_routes::SpendRouteHandles;
use crate::spend::tag_reports::store::{PostgresTagReportStore, TagReportStore};
use crate::spend::totals::store::{PostgresTotalsStore, TotalsStore};
use crate::spend::totals::{
    prometheus::{ProductionDailySpend, daily_spend_source},
    state::TotalsState,
};
use crate::spend::visibility::{postgres::PostgresVisibility, service::SpendLogVisibility};
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, user_lookup};
use crate::state::shared::shared_stores;

pub(super) fn report_users(state: &Arc<ServerState>) -> Option<Arc<UserLookup>> {
    let tasks = &state.auth_key_lookup.tasks;
    let settings = &state.end_user_identity.validation.settings;
    // Exports still need a user lookup to answer db_not_connected when the database is absent.
    state
        .auth_key_validation
        .user_lookup(state, Some(tasks))
        .or_else(|| {
            let memory = production_cache(&settings.cache)?;
            user_lookup(None, &memory, settings, tasks)
        })
}

fn log_payload(
    state: &ServerState,
    visibility: Option<Arc<SpendLogVisibility>>,
) -> LogPayloadState {
    let loggers: Arc<dyn ActiveLoggers> = Arc::new(RegistryLoggers {
        registry: Arc::clone(&state.shared.callbacks),
    });
    let storage = &state.config.sections.spend_storage;
    LogPayloadState {
        notices: Arc::clone(&state.proxy_diagnostics.notices),
        visibility,
        cold_storage: Arc::new(ColdStorageHandler {
            injected: None,
            selected: storage.cold_storage_custom_logger.clone(),
            loggers: Arc::clone(&loggers),
        }),
        loggers,
    }
}

pub(super) fn logs(
    state: &ServerState,
    users: Option<Arc<UserLookup>>,
) -> (
    SessionsState,
    LogListState,
    LogResultsState,
    LogPayloadState,
) {
    let db = shared_stores(&state.shared);
    let scope = db.clone().zip(users).map(|(stores, lookup)| {
        Arc::new(SpendLogVisibility {
            store: Arc::new(PostgresVisibility { stores }),
            users: lookup,
        })
    });
    let sessions = SessionsState {
        store: db
            .clone()
            .map(|stores| -> Arc<dyn SessionsStore> { Arc::new(PostgresSessions { stores }) }),
        scope: scope
            .clone()
            .map(|view| -> Arc<dyn SessionTeamScope> { view }),
    };
    let results = db
        .clone()
        .map(|stores| Arc::new(PostgresLogResults { stores }));
    let log_list = LogListState {
        store: db.map(|stores| -> Arc<dyn LogListStore> { Arc::new(PostgresLogList { stores }) }),
        sessions: sessions.store.clone(),
        scope: scope.clone().map(|view| -> Arc<dyn LogListScope> { view }),
        enricher: results
            .clone()
            .map(|reader| -> Arc<dyn SessionAggregateReader> { reader }),
    };
    let log_results = LogResultsState {
        store: results.map(|reader| -> Arc<dyn LogResultsStore> { reader }),
    };
    (sessions, log_list, log_results, log_payload(state, scope))
}

pub(super) fn handles(
    state: &ServerState,
    users: Option<Arc<UserLookup>>,
    prices: Arc<EstimatesState>,
) -> SpendRouteHandles<ProductionDailySpend> {
    let (sessions, log_list, log_results, log_payload) = logs(state, users);
    let shared = &state.shared;
    let database = &shared.db;
    let db = || database.as_deref().cloned();
    let sections = &state.config.sections;
    let urls = &sections.database_urls;
    let diagnostics =
        production_state(database.clone(), urls, &shared.environment, &shared.secrets);
    let totals = TotalsState {
        store: db()
            .map(|store| -> Arc<dyn TotalsStore> { Arc::new(PostgresTotalsStore { store }) }),
        prometheus: daily_spend_source(&shared.environment, &shared.http),
        max_budget: sections.spend_storage.max_budget,
    };
    let capture = capture_handle(state);
    let scoped = || shared_stores(shared).map(|stores| PostgresScopedReportStore { stores });
    SpendRouteHandles {
        activity: activity_state(state),
        diagnostics,
        totals,
        estimates: prices,
        sessions,
        log_list,
        log_results,
        capture,
        log_payload,
        tag_reports: db()
            .map(|store| -> Arc<dyn TagReportStore> { Arc::new(PostgresTagReportStore { store }) }),
        reports: scoped().map(|reports| -> Arc<dyn ScopedReportStore> { Arc::new(reports) }),
        global_report: scoped().map(|reports| -> Arc<dyn GlobalReportStore> {
            Arc::new(PostgresGlobalReportStore { reports })
        }),
    }
}
