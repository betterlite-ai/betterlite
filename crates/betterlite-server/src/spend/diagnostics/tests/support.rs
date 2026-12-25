use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::postgres_store::errors::DbError;
use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::spend::diagnostics::refresh::{MaterializedViewRefresh, RefreshError};
use crate::spend::diagnostics::rows::{DeploymentExceptionRow, EndUserSpendRow, ExceptionRow};
use crate::spend::diagnostics::state::{Clock, DiagnosticsState};
use crate::spend::diagnostics::store::{
    ChartRequest, DiagnosticsStore, DiagnosticsStoreError, EndUserSpendRequest,
};

pub(super) struct FakeStore {
    pub(super) deployment: Option<Vec<DeploymentExceptionRow>>,
    pub(super) exceptions: Option<Vec<ExceptionRow>>,
    pub(super) end_users: Option<Vec<Option<String>>>,
    pub(super) spend: Vec<EndUserSpendRow>,
    pub(super) relkind: Option<String>,
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) failing: bool,
    pub(super) team_write_fails: bool,
}

pub(super) fn fake_store() -> FakeStore {
    FakeStore {
        deployment: None,
        exceptions: None,
        end_users: None,
        spend: Vec::new(),
        relkind: None,
        calls: Mutex::new(Vec::new()),
        failing: false,
        team_write_fails: false,
    }
}

impl FakeStore {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, call: String) -> Result<(), DiagnosticsStoreError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        if self.failing {
            return Err(DiagnosticsStoreError::Database(DbError::NoDbConnected));
        }
        Ok(())
    }
}

fn chart_call(name: &str, request: &ChartRequest<'_>) -> String {
    format!(
        "{name}({},{},{})",
        request.start.to_rfc3339(),
        request.end.to_rfc3339(),
        request.model_group
    )
}

fn spend_call(request: &EndUserSpendRequest<'_>) -> String {
    let start = request.start.to_rfc3339();
    let end = request.end.to_rfc3339();
    let api_key = request.api_key.unwrap_or("<none>");
    format!("end_user_spend({start},{end},{api_key})")
}

#[async_trait]
impl DiagnosticsStore for FakeStore {
    async fn deployment_exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<DeploymentExceptionRow>>, DiagnosticsStoreError> {
        self.record(chart_call("deployment_exceptions", &request))?;
        Ok(self.deployment.clone())
    }

    async fn exceptions(
        &self,
        request: ChartRequest<'_>,
    ) -> Result<Option<Vec<ExceptionRow>>, DiagnosticsStoreError> {
        self.record(chart_call("exceptions", &request))?;
        Ok(self.exceptions.clone())
    }

    async fn all_end_users(&self) -> Result<Option<Vec<Option<String>>>, DiagnosticsStoreError> {
        self.record("all_end_users".to_owned())?;
        Ok(self.end_users.clone())
    }

    async fn end_user_spend(
        &self,
        request: EndUserSpendRequest<'_>,
    ) -> Result<Vec<EndUserSpendRow>, DiagnosticsStoreError> {
        self.record(spend_call(&request))?;
        Ok(self.spend.clone())
    }

    async fn reset_key_spends(&self) -> Result<(), DiagnosticsStoreError> {
        self.record("reset_key_spends".to_owned())
    }

    async fn reset_team_spends(&self) -> Result<(), DiagnosticsStoreError> {
        self.record("reset_team_spends".to_owned())?;
        if self.team_write_fails {
            return Err(DiagnosticsStoreError::Database(DbError::NoDbConnected));
        }
        Ok(())
    }

    async fn monthly_global_spend_relkind(&self) -> Result<Option<String>, DiagnosticsStoreError> {
        self.record("monthly_global_spend_relkind".to_owned())?;
        Ok(self.relkind.clone())
    }
}

pub(super) struct FakeRefresh {
    pub(super) failure: bool,
    pub(super) calls: Mutex<Vec<String>>,
}

pub(super) fn fake_refresh(failure: bool) -> FakeRefresh {
    FakeRefresh {
        failure,
        calls: Mutex::new(Vec::new()),
    }
}

impl FakeRefresh {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MaterializedViewRefresh for FakeRefresh {
    async fn refresh_monthly_global_spend(&self) -> Result<(), RefreshError> {
        self.calls
            .lock()
            .unwrap()
            .push("refresh_monthly_global_spend".to_owned());
        if self.failure {
            return Err(RefreshError::Timeout);
        }
        Ok(())
    }
}

pub(super) struct FixedClock(pub(super) DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

pub(super) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap()
}

pub(super) fn state(
    store: Option<&Arc<FakeStore>>,
    refresh: Option<&Arc<FakeRefresh>>,
    now: DateTime<Utc>,
) -> DiagnosticsState {
    let store_port: Option<Arc<dyn DiagnosticsStore>> = store.map(|fake| {
        let handle: Arc<dyn DiagnosticsStore> = Arc::<FakeStore>::clone(fake);
        handle
    });
    let refresh_port: Option<Arc<dyn MaterializedViewRefresh>> = refresh.map(|fake| {
        let handle: Arc<dyn MaterializedViewRefresh> = Arc::<FakeRefresh>::clone(fake);
        handle
    });
    DiagnosticsState {
        store: store_port,
        refresh: refresh_port,
        clock: Arc::new(FixedClock(now)),
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    pub(super) fn decode<T>(&self) -> T
    where
        T: for<'de> Deserialize<'de>,
    {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub(super) async fn call(
    method: Method,
    uri: &str,
    body: &str,
    identity: Option<&Principal>,
    state: DiagnosticsState,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body.to_owned()))
        .unwrap();
    if let Some(holder) = identity {
        request.extensions_mut().insert(AuthContext {
            principal: holder.clone(),
        });
    }
    reply(super::super::routes(state), request).await
}

async fn reply(application: Router, request: Request<Body>) -> Reply {
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Reply { status, body }
}

pub(super) fn master_key() -> Principal {
    master_caller().principal
}

pub(super) fn day(month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2024, month, day).unwrap()
}

pub(super) fn deployment_row(
    api_base: &str,
    date: NaiveDate,
    num_rate_limit_exceptions: i64,
) -> DeploymentExceptionRow {
    DeploymentExceptionRow {
        api_base: api_base.to_owned(),
        date,
        num_rate_limit_exceptions,
    }
}

pub(super) fn exception_row(date: NaiveDate, num_rate_limit_exceptions: i64) -> ExceptionRow {
    ExceptionRow {
        date,
        num_rate_limit_exceptions,
    }
}

pub(super) fn end_user_row(
    end_user: Option<&str>,
    total_count: i64,
    total_spend: &str,
) -> EndUserSpendRow {
    EndUserSpendRow {
        end_user: end_user.map(str::to_owned),
        total_count,
        total_spend: Some(total_spend.parse::<Decimal>().unwrap()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct DetailBody {
    pub(super) detail: DetailMessage,
}

#[derive(Debug, Deserialize)]
pub(super) struct DetailMessage {
    pub(super) error: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct InternalBody {
    pub(super) error: InternalMessage,
}

#[derive(Debug, Deserialize)]
pub(super) struct InternalMessage {
    pub(super) message: String,
    #[serde(rename = "type")]
    pub(super) kind: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct ValidationBody {
    pub(super) detail: Vec<ValidationIssue>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ValidationIssue {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) loc: Vec<String>,
    pub(super) msg: String,
}
