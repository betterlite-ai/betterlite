#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::{UserAlertSink as _, UserBudgetAlert};
use betterlite_auth::auth_key_budgets::alerts::{
    BudgetAlert, BudgetAlertKind as KeyAlertKind, BudgetAlertSink as KeyBudgetAlertSink,
    EventGroup as KeyEventGroup,
};
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_model_budgets::global_spend::{
    EventGroup, ProxyBudgetAlert, ProxyBudgetAlertSink as _,
};
use betterlite_auth::auth_tenant_budgets::alerts::{
    TenantAlert, TenantAlertKind, TenantAlertSink, TenantEventGroup,
};
use betterlite_auth::team_budget_admission::alerts::{TeamAlert, TeamAlertKind, TeamAlertSink};
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use crate::failure_hook::alerts::ProxyAlerts;
use crate::failure_hook::ports::{
    AlertingClient, BudgetAlertKind, CallInfo, Clock, EntityType, FailureService, ServiceLogging,
    SlackAlert, SlackAlerting, UsageCache,
};

use super::{BudgetAlerts, CommonAlerts};

struct QuietUsage;

#[async_trait]
impl UsageCache for QuietUsage {
    async fn set_local(&self, _key: &str, _value: &str, _ttl: Duration) {}
}

struct QuietLogging;

#[async_trait]
impl ServiceLogging for QuietLogging {
    async fn async_service_failure_hook(
        &self,
        _service: FailureService,
        _duration: Duration,
        _error: &str,
        _call_type: &str,
    ) {
    }
}

struct WallClock;

impl Clock for WallClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

#[derive(Default)]
struct RecordingSlack {
    calls: Mutex<Vec<(BudgetAlertKind, CallInfo)>>,
}

#[async_trait]
impl SlackAlerting for RecordingSlack {
    fn alerting_configured(&self) -> bool {
        true
    }

    async fn failed_tracking_alert(&self, _error_message: &str, _failing_model: &str) {}

    async fn budget_alerts(&self, kind: BudgetAlertKind, user_info: &CallInfo) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((kind, user_info.clone()));
    }

    async fn send_alert(&self, _alert: SlackAlert<'_>) {}

    async fn response_taking_too_long(&self, _data: Option<JsonMap>) {}
}

fn proxy_alerts(slack: Arc<RecordingSlack>) -> ProxyAlerts {
    ProxyAlerts {
        alerting: Some(vec![AlertingClient::Slack]),
        alert_types: Vec::new(),
        alerting_threshold: Duration::ZERO,
        proxy_base_url: None,
        usage_cache: Arc::new(QuietUsage),
        slack,
        email: None,
        service_logging: Arc::new(QuietLogging),
        sentry: None,
        redactor: None,
        clock: Arc::new(WallClock),
        tasks: TaskTracker::new(),
    }
}

// a key budget alert as B751 hands it over, with the alert emails it carries
fn key_alert(kind: KeyAlertKind, event_group: KeyEventGroup) -> BudgetAlert {
    BudgetAlert {
        kind,
        spend: Decimal::new(25, 1),
        max_budget: Some(Money::Finite(Decimal::new(5, 0))),
        soft_budget: None,
        token: Some(SecretString::from("sk-token".to_owned())),
        user_id: Some("user-1".to_owned()),
        team_id: Some("team-1".to_owned()),
        team_alias: None,
        organization_id: None,
        user_email: Some("user@example.com".to_owned()),
        key_alias: Some("key-alias".to_owned()),
        event_group,
        max_budget_alert_emails: Some(BTreeMap::from([(
            "ops@example.com".to_owned(),
            vec!["admin@example.com".to_owned()],
        )])),
    }
}

// budget_alerts(type="proxy_budget", user_info=CallInfo(...)), spawned rather than awaited
#[tokio::test]
async fn schedule_spawns_the_proxy_budget_alert() {
    let slack = Arc::new(RecordingSlack::default());
    let alerts = Arc::new(Mutex::new(Some(Arc::new(proxy_alerts(Arc::clone(&slack))))));
    let tasks = TaskTracker::new();
    let sink = BudgetAlerts {
        alerts,
        tasks: tasks.clone(),
    };
    sink.schedule(ProxyBudgetAlert {
        admin_name: "default_user_id".to_owned(),
        token: "sk-token".to_owned(),
        max_budget: Decimal::new(10, 0),
        spend: Decimal::new(75, 1),
        event_group: EventGroup::Proxy,
    });
    tasks.close();
    tasks.wait().await;
    let calls = slack
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(calls.len(), 1_usize);
    let (kind, info) = &calls[0];
    assert_eq!(*kind, BudgetAlertKind::ProxyBudget);
    assert_eq!(info.spend, Decimal::new(75, 1));
    assert_eq!(info.max_budget, Some(Decimal::new(10, 0)));
    assert_eq!(info.token.as_deref(), Some("sk-token"));
    assert_eq!(info.user_id.as_deref(), Some("default_user_id"));
    assert_eq!(info.event_group, EntityType::Proxy);
    assert!(info.soft_budget.is_none());
    assert!(info.customer_id.is_none());
    assert!(info.team_id.is_none());
}

// B754's four alert sites: each forwards to budget_alerts with the kind and the CallInfo LiteLLM builds there
#[tokio::test]
async fn common_alerts_forward_the_user_budget() {
    let (slack, tasks, sink) = recording_alerts();
    sink.schedule_user_budget(UserBudgetAlert {
        spend: Decimal::new(75, 1),
        max_budget: Money::Finite(Decimal::new(10, 0)),
        user_id: "user-1".to_owned(),
        user_email: Some("user@example.com".to_owned()),
        event_group: "user",
    });
    let calls = recorded(&slack, tasks).await;
    assert_eq!(calls.len(), 1_usize);
    let (kind, info) = &calls[0];
    assert_eq!(*kind, BudgetAlertKind::UserBudget);
    assert_eq!(info.spend, Decimal::new(75, 1));
    assert_eq!(info.max_budget, Some(Decimal::new(10, 0)));
    assert_eq!(info.user_id.as_deref(), Some("user-1"));
    assert_eq!(info.event_group, EntityType::User);
}

#[tokio::test]
async fn common_alerts_forward_each_key_budget_kind() {
    let (slack, tasks, sink) = recording_alerts();
    KeyBudgetAlertSink::schedule(
        &sink,
        key_alert(KeyAlertKind::TokenBudget, KeyEventGroup::TeamMember),
    );
    KeyBudgetAlertSink::schedule(
        &sink,
        key_alert(KeyAlertKind::SoftBudget, KeyEventGroup::TeamMember),
    );
    let calls = recorded(&slack, tasks).await;
    assert_eq!(calls.len(), 2_usize);
    let key = forwarded(&calls, BudgetAlertKind::TokenBudget);
    assert_eq!(key.event_group, EntityType::TeamMember);
    assert_eq!(key.user_email.as_deref(), Some("user@example.com"));
    assert_eq!(
        key.max_budget_alert_emails,
        Some(BTreeMap::from([(
            "ops@example.com".to_owned(),
            vec!["admin@example.com".to_owned()],
        )]))
    );
    let soft = forwarded(&calls, BudgetAlertKind::SoftBudget);
    assert_eq!(soft.event_group, EntityType::TeamMember);
    assert_eq!(soft.key_alias.as_deref(), Some("key-alias"));
}

#[tokio::test]
async fn common_alerts_forward_the_key_group_max_alert() {
    let (slack, tasks, sink) = recording_alerts();
    KeyBudgetAlertSink::schedule(
        &sink,
        key_alert(KeyAlertKind::MaxBudgetAlert, KeyEventGroup::Key),
    );
    let calls = recorded(&slack, tasks).await;
    let alert = forwarded(&calls, BudgetAlertKind::MaxBudgetAlert);
    assert_eq!(alert.event_group, EntityType::Key);
}

#[tokio::test]
async fn common_alerts_forward_the_team_budget() {
    let (slack, tasks, sink) = recording_alerts();
    TeamAlertSink::schedule(
        &sink,
        TeamAlert {
            kind: TeamAlertKind::TeamBudget,
            spend: Decimal::new(45, 1),
            max_budget: Some(Decimal::new(5, 0)),
            soft_budget: Some(Decimal::new(3, 0)),
            token: Some(SecretString::from("sk-team".to_owned())),
            user_id: Some("user-1".to_owned()),
            team_id: Some("team-1".to_owned()),
            team_alias: Some("Team One".to_owned()),
            organization_id: Some("org-1".to_owned()),
            key_alias: Some("key-alias".to_owned()),
            alert_emails: Some(vec!["ops@example.com".to_owned()]),
        },
    );
    let calls = recorded(&slack, tasks).await;
    let team = forwarded(&calls, BudgetAlertKind::TeamBudget);
    assert_eq!(team.spend, Decimal::new(45, 1));
    assert_eq!(team.max_budget, Some(Decimal::new(5, 0)));
    assert_eq!(team.team_id.as_deref(), Some("team-1"));
    assert_eq!(team.key_alias.as_deref(), Some("key-alias"));
    assert_eq!(team.event_group, EntityType::Team);
    assert_eq!(team.alert_emails, Some(vec!["ops@example.com".to_owned()]));
}

#[tokio::test]
async fn common_alerts_forward_the_tenant_budget() {
    let (slack, tasks, sink) = recording_alerts();
    TenantAlertSink::schedule(
        &sink,
        TenantAlert {
            kind: TenantAlertKind::ProjectBudget,
            event_group: TenantEventGroup::Project,
            spend: Decimal::new(15, 1),
            max_budget: Some(Decimal::new(2, 0)),
            soft_budget: None,
            token: None,
            user_id: Some("user-1".to_owned()),
            team_id: Some("team-1".to_owned()),
            team_alias: None,
            organization_id: Some("org-1".to_owned()),
        },
    );
    let calls = recorded(&slack, tasks).await;
    let tenant = forwarded(&calls, BudgetAlertKind::ProjectBudget);
    assert_eq!(tenant.organization_id.as_deref(), Some("org-1"));
    assert_eq!(tenant.event_group, EntityType::Project);
}

#[tokio::test]
async fn common_alerts_forward_the_organization_budget() {
    let (slack, tasks, sink) = recording_alerts();
    TenantAlertSink::schedule(
        &sink,
        TenantAlert {
            kind: TenantAlertKind::OrganizationBudget,
            event_group: TenantEventGroup::Organization,
            spend: Decimal::new(55, 1),
            max_budget: Some(Decimal::new(6, 0)),
            soft_budget: None,
            token: None,
            user_id: None,
            team_id: None,
            team_alias: None,
            organization_id: Some("org-1".to_owned()),
        },
    );
    let calls = recorded(&slack, tasks).await;
    let organization = forwarded(&calls, BudgetAlertKind::OrganizationBudget);
    assert_eq!(organization.spend, Decimal::new(55, 1));
    assert_eq!(organization.max_budget, Some(Decimal::new(6, 0)));
    assert_eq!(organization.organization_id.as_deref(), Some("org-1"));
    assert_eq!(organization.event_group, EntityType::Organization);
    assert!(organization.token.is_none());
}

fn recording_alerts() -> (Arc<RecordingSlack>, TaskTracker, CommonAlerts) {
    let slack = Arc::new(RecordingSlack::default());
    let alerts = Arc::new(Mutex::new(Some(Arc::new(proxy_alerts(Arc::clone(&slack))))));
    let tasks = TaskTracker::new();
    let sink = CommonAlerts {
        alerts,
        tasks: tasks.clone(),
    };
    (slack, tasks, sink)
}

async fn recorded(
    slack: &Arc<RecordingSlack>,
    tasks: TaskTracker,
) -> Vec<(BudgetAlertKind, CallInfo)> {
    tasks.close();
    tasks.wait().await;
    slack
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn forwarded(calls: &[(BudgetAlertKind, CallInfo)], kind: BudgetAlertKind) -> &CallInfo {
    calls
        .iter()
        .find(|(seen, _)| *seen == kind)
        .map(|(_, info)| info)
        .expect("the alert is forwarded")
}
