use std::future::ready;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_db::gateway_request_tracking::GatewayRequestClock;
use betterlite_db::model_usage_reads::{
    DailyDeploymentUsage, DateUsage, Deployment, DeploymentUsage, ModelUsageReads, TaskUsage,
    UsageReadFuture, UsageSums, UsageWindow,
};
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, TimeZone as _, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Number;
use tower::ServiceExt as _;

use super::super::{ModelInsightsState, routes};

pub(super) const ADMIN: Option<&str> = Some("platform_admin");
pub(super) const VIEWER: Option<&str> = Some("platform_viewer");
pub(super) const ORG_ADMIN: Option<&str> = Some("org_admin");
pub(super) const INTERNAL_USER: Option<&str> = Some("team_member");

// (model, request_count, spend in cents, prompt_tokens, completion_tokens): requests, spend and tokens each rank the twelve differently
pub(super) const RANKED: [(&str, i64, i64, i64, i64); 12] = [
    ("m0", 0, 1100, 0, 0),
    ("m1", 1, 1000, 4, 1),
    ("m2", 2, 900, 10, 0),
    ("m3", 3, 800, 2, 1),
    ("m4", 4, 700, 8, 0),
    ("m5", 5, 600, 0, 1),
    ("m6", 6, 500, 6, 0),
    ("m7", 7, 400, 10, 1),
    ("m8", 8, 300, 4, 0),
    ("m9", 9, 200, 8, 1),
    ("m10", 10, 100, 2, 0),
    ("m11", 11, 0, 6, 1),
];

struct FixedClock {
    now: DateTime<Utc>,
}

impl GatewayRequestClock for FixedClock {
    fn utc_now(&self) -> DateTime<Utc> {
        self.now
    }
}

#[derive(Default)]
pub(super) struct FakeReads {
    pub(super) deployments: Vec<DeploymentUsage>,
    pub(super) daily: Vec<DailyDeploymentUsage>,
    pub(super) dates: Vec<DateUsage>,
    pub(super) tasks: Vec<TaskUsage>,
    pub(super) windows: Mutex<Vec<UsageWindow>>,
    pub(super) daily_requests: Mutex<Vec<Vec<Deployment>>>,
}

pub(super) fn fake(
    deployments: Vec<DeploymentUsage>,
    daily: Vec<DailyDeploymentUsage>,
    dates: Vec<DateUsage>,
    tasks: Vec<TaskUsage>,
) -> Arc<FakeReads> {
    Arc::new(FakeReads {
        deployments,
        daily,
        dates,
        tasks,
        windows: Mutex::default(),
        daily_requests: Mutex::default(),
    })
}

pub(super) fn empty() -> Arc<FakeReads> {
    Arc::new(FakeReads::default())
}

impl FakeReads {
    pub(super) fn windows(&self) -> Vec<UsageWindow> {
        self.windows.lock().unwrap().clone()
    }

    pub(super) fn daily_requests(&self) -> Vec<Vec<Deployment>> {
        self.daily_requests.lock().unwrap().clone()
    }
}

impl ModelUsageReads for FakeReads {
    fn by_deployment<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DeploymentUsage>> {
        self.windows.lock().unwrap().push(window.clone());
        Box::pin(ready(Ok(self.deployments.clone())))
    }

    fn daily_by_deployment<'reads>(
        &'reads self,
        _window: &'reads UsageWindow,
        deployments: &'reads [Deployment],
    ) -> UsageReadFuture<'reads, Vec<DailyDeploymentUsage>> {
        self.daily_requests
            .lock()
            .unwrap()
            .push(deployments.to_vec());
        Box::pin(ready(Ok(self.daily.clone())))
    }

    fn by_date<'reads>(
        &'reads self,
        _window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<DateUsage>> {
        Box::pin(ready(Ok(self.dates.clone())))
    }

    fn by_task<'reads>(
        &'reads self,
        window: &'reads UsageWindow,
    ) -> UsageReadFuture<'reads, Vec<TaskUsage>> {
        self.windows.lock().unwrap().push(window.clone());
        Box::pin(ready(Ok(self.tasks.clone())))
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: String,
}

impl Reply {
    pub(super) fn read<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_str(&self.body).unwrap()
    }
}

// HTTPException's body, which holds the detail alone
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Detail {
    pub(super) detail: String,
}

#[derive(Deserialize)]
pub(super) struct ErrorBody {
    pub(super) error: ErrorFields,
}

#[derive(Deserialize)]
pub(super) struct ErrorFields {
    pub(super) message: String,
    #[serde(rename = "type")]
    pub(super) kind: String,
}

// the window both answers start with
#[derive(Deserialize)]
pub(super) struct Window {
    pub(super) start_date: String,
    pub(super) end_date: String,
}

#[derive(Deserialize)]
pub(super) struct InsightsBody {
    pub(super) daily: Vec<ModelRow>,
    pub(super) daily_totals: Vec<DailyTotal>,
    pub(super) top_models: Vec<ModelRow>,
}

#[derive(Deserialize)]
pub(super) struct ModelRow {
    pub(super) model: String,
    pub(super) date: Option<String>,
}

// the float fields stay JSON numbers, so a test compares the text LiteLLM prints
#[derive(Deserialize)]
pub(super) struct DailyTotal {
    pub(super) spend: Number,
    pub(super) requests: i64,
}

#[derive(Deserialize)]
pub(super) struct TasksBody {
    pub(super) tasks: Vec<TaskRow>,
}

#[derive(Deserialize)]
pub(super) struct TaskRow {
    pub(super) task_type: String,
    pub(super) label: String,
    pub(super) value: Number,
    pub(super) share: Number,
    pub(super) leader: String,
    pub(super) provider: String,
}

// the clock reads one minute before midnight UTC, so a local-time default would land on the next day
pub(super) fn app(reads: Option<&Arc<FakeReads>>) -> Router {
    routes(ModelInsightsState {
        reads: reads.map(|fake| -> Arc<dyn ModelUsageReads> { Arc::<FakeReads>::clone(fake) }),
        clock: Arc::new(FixedClock {
            now: Utc.with_ymd_and_hms(2026, 3, 15, 23, 59, 0).unwrap(),
        }),
    })
}

pub(super) async fn send(app: Router, method: &str, uri: &str, role: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    if let Some(role_name) = role {
        let source = format!(
            r#"{{"principal_type":"human","subject":"user","roles":["{role_name}"],"auth_method":"api_key"}}"#
        );
        request.extensions_mut().insert(AuthContext {
            principal: serde_json::from_str(&source).unwrap(),
        });
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

pub(super) async fn get(reads: Option<&Arc<FakeReads>>, uri: &str, role: Option<&str>) -> Reply {
    send(app(reads), "GET", uri, role).await
}

pub(super) fn deployment(model_group: &str, model: &str, provider: &str) -> Deployment {
    Deployment {
        model_group: model_group.to_owned(),
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
    }
}

pub(super) fn sums(spend: Decimal, tokens: (i64, i64), counts: (i64, i64, i64)) -> UsageSums {
    UsageSums {
        spend,
        prompt_tokens: tokens.0,
        completion_tokens: tokens.1,
        request_count: counts.0,
        successful_requests: counts.1,
        failed_requests: counts.2,
    }
}

pub(super) fn usage(deployment: Deployment, sums: UsageSums) -> DeploymentUsage {
    DeploymentUsage { deployment, sums }
}

pub(super) fn task(task_type: &str, deployment: Deployment, sums: UsageSums) -> TaskUsage {
    TaskUsage {
        task_type: task_type.to_owned(),
        usage: DeploymentUsage { deployment, sums },
    }
}

pub(super) fn ranked_deployments() -> Vec<DeploymentUsage> {
    RANKED
        .iter()
        .map(|(model, requests, cents, prompt, completion)| {
            usage(
                deployment("ranked", model, "openai"),
                sums(
                    Decimal::new(*cents, 2),
                    (*prompt, *completion),
                    (*requests, *requests, 0),
                ),
            )
        })
        .collect()
}

pub(super) fn window(start: &str, end: &str) -> UsageWindow {
    UsageWindow {
        start: start.to_owned(),
        end: end.to_owned(),
    }
}
