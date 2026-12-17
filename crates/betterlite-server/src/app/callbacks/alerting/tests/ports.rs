use std::collections::{BTreeMap, BTreeSet};
use std::ops::Sub as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::outage_alerts::ports::{
    DeploymentWrite, OutageApiBase as _, OutageClock as _, OutageDeployment,
    OutageDeployments as _, OutageProviders as _, OutageStore as _, ProviderResolution,
    RegionWrite,
};
use betterlite_logging::outage_alerts::record::{OutageRecord, RegionOutageRecord};
use betterlite_models::api_base_lookup::{ApiBaseHooks as _, LoginFreeProvider};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use chrono::{TimeDelta, Utc};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use super::super::events::metrics::{DailyMetricsCache, LoggedEvent};
use super::super::outage::error::OutageError;
use super::super::outage::router::RouterOutagePorts;
use super::super::outage::{OutageCache, SystemOutageClock};
use super::super::spend::{SpendCache, SpendSender, SystemSpendClock, hours_in_a_day};
use super::support::{
    API_BASE, DEPLOYMENT_ID, START_SECONDS, add_deployment, clock_at, logging, logging_at,
    no_router, queued, routers, text_params,
};
use crate::alerting::deployment_reports::deployment_metrics::DailyReportCache as _;
use crate::alerting::spend_reports::{
    SpendAlertCache as _, SpendAlertClock as _, SpendAlertSender as _,
};
use crate::router_views::RouterViews;

const GEMINI_PRO_GENERATE: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:generateContent";

fn ports(routers: &RouterViews) -> RouterOutagePorts {
    RouterOutagePorts {
        view: routers.current(),
        catalog: Arc::new(ModelCatalog::default()),
    }
}

#[tokio::test]
async fn deployment_outage_records_round_trip_and_expire_after_their_ttl() {
    let seconds = clock_at(START_SECONDS);
    let store = OutageCache {
        cache: logging_at(vec![AlertType::OutageAlerts], &[], &seconds).internal_usage_cache(),
    };
    let record = OutageRecord {
        model_id: DEPLOYMENT_ID.to_owned(),
        alerts: vec![500_i64, 503_i64],
        minor_alert_sent: true,
        major_alert_sent: false,
        last_updated_at: 1_700_000_000.5_f64,
    };
    let write = DeploymentWrite {
        key: DEPLOYMENT_ID,
        record: &record,
        ttl_seconds: Some(60_u32),
    };
    store.set_outage_record(write).await.unwrap();
    assert_eq!(store.get_outage_record("other").await.unwrap(), None);
    seconds.store(1_059.0_f64.to_bits(), Ordering::SeqCst);
    assert_eq!(
        store.get_outage_record(DEPLOYMENT_ID).await.unwrap(),
        Some(record)
    );
    seconds.store(1_061.0_f64.to_bits(), Ordering::SeqCst);
    assert_eq!(store.get_outage_record(DEPLOYMENT_ID).await.unwrap(), None);
}

#[tokio::test]
async fn region_outage_records_without_a_ttl_expire_after_the_usage_cache_default() {
    let seconds = clock_at(START_SECONDS);
    let store = OutageCache {
        cache: logging_at(vec![AlertType::RegionOutageAlerts], &[], &seconds)
            .internal_usage_cache(),
    };
    let region = RegionOutageRecord {
        provider_region_id: "openaius-east-1".to_owned(),
        alerts: vec![408_i64],
        minor_alert_sent: false,
        major_alert_sent: false,
        last_updated_at: 1_700_000_000.0_f64,
        deployment_ids: BTreeSet::from([DEPLOYMENT_ID.to_owned()]),
    };
    let write = RegionWrite {
        key: "openaius-east-1",
        record: &region,
        ttl_seconds: None,
    };
    store.set_region_outage_record(write).await.unwrap();
    seconds.store(1_000.5_f64.to_bits(), Ordering::SeqCst);
    let read = store.get_region_outage_record("openaius-east-1").await;
    assert_eq!(read.unwrap(), Some(region));
    seconds.store(1_001.5_f64.to_bits(), Ordering::SeqCst);
    let expired = store.get_region_outage_record("openaius-east-1").await;
    assert_eq!(expired.unwrap(), None);
}

#[tokio::test]
async fn a_cached_value_that_is_not_a_record_is_an_error() {
    let logging = logging(vec![AlertType::OutageAlerts]);
    let cache = logging.internal_usage_cache();
    let metrics = DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Failure,
    };
    metrics
        .set(DEPLOYMENT_ID, &Json::Text("SENT".to_owned()))
        .await;
    let read = OutageCache { cache }.get_outage_record(DEPLOYMENT_ID).await;
    assert!(matches!(read, Err(OutageError::Record(_))));
}

#[test]
fn router_ports_map_the_deployment_and_its_regions() {
    let routers = routers();
    add_deployment(
        &routers,
        "regional-1",
        text_params(&[
            ("model", "bedrock/anthropic.claude-v2"),
            ("custom_llm_provider", "bedrock"),
            ("region_name", "eu"),
            ("vertex_location", "europe-west4"),
            ("aws_region_name", "eu-west-1"),
            ("watsonx_region_name", "eu-de"),
        ]),
    );
    let ports = ports(&routers);
    assert_eq!(
        ports.deployment("regional-1").unwrap(),
        Some(OutageDeployment {
            model: "bedrock/anthropic.claude-v2".to_owned(),
            custom_llm_provider: Some("bedrock".to_owned()),
            region_name: Some("eu".to_owned()),
            vertex_location: Some("europe-west4".to_owned()),
            aws_region_name: Some("eu-west-1".to_owned()),
            watsonx_region_name: Some("eu-de".to_owned()),
        })
    );
    assert_eq!(ports.deployment("missing").unwrap(), None);
    assert_eq!(
        ports.get_llm_provider("openai/gpt-4o").unwrap(),
        ProviderResolution {
            model: "gpt-4o".to_owned(),
            provider: "openai".to_owned(),
        }
    );
}

#[test]
fn router_ports_resolve_the_explicit_api_base() {
    let ports = ports(&routers());
    assert_eq!(
        ports.api_base("gpt-4o", DEPLOYMENT_ID).unwrap().as_deref(),
        Some(API_BASE)
    );
    assert!(matches!(
        ports.api_base("gpt-4o", "missing"),
        Err(OutageError::MissingDeployment { .. })
    ));
}

#[rstest]
#[case::without_stream(false, "rawPredict")]
#[case::with_stream(true, "streamRawPredict")]
fn router_ports_resolve_the_vertex_claude_api_base(#[case] stream: bool, #[case] action: &str) {
    let routers = routers();
    let mut params = text_params(&[
        ("model", "vertex_ai/claude-3-5-sonnet"),
        ("vertex_location", "us-east5"),
        ("vertex_project", "project-1"),
    ]);
    params.insert("stream".to_owned(), Json::Bool(stream));
    add_deployment(&routers, "vertex-1", params);
    let resolved = ports(&routers).api_base("claude-3-5-sonnet", "vertex-1");
    assert_eq!(
        resolved.unwrap(),
        Some(format!(
            "https://us-east5-aiplatform.googleapis.com/v1/projects/project-1/locations/us-east5/publishers/anthropic/models/claude-3-5-sonnet:{action}"
        ))
    );
}

#[rstest]
#[case::base_url_without_api_base(
    &[("model", "gemini/gemini-pro"), ("base_url", "https://alias.test/v1")],
    "https://alias.test/v1"
)]
#[case::declared_provider_for_an_unprefixed_model(
    &[("model", "gemini-pro"), ("custom_llm_provider", "gemini")],
    GEMINI_PRO_GENERATE
)]
fn router_ports_pass_the_deployment_params_to_get_api_base(
    #[case] params: &[(&str, &str)],
    #[case] expected: &str,
) {
    let routers = routers();
    add_deployment(&routers, "params-1", text_params(params));
    let resolved = ports(&routers).api_base("gemini-pro", "params-1");
    assert_eq!(resolved.unwrap().as_deref(), Some(expected));
}

#[test]
fn router_ports_without_a_router_find_no_deployment() {
    let ports = ports(&no_router());
    assert_eq!(ports.deployment(DEPLOYMENT_ID).unwrap(), None);
}

#[test]
fn router_ports_answer_the_api_base_hooks() {
    let ports = ports(&routers());
    assert_eq!(
        ports.login_free_api_base(LoginFreeProvider::GithubCopilot),
        None
    );
    assert_eq!(
        ports
            .vertex_claude_url("us-east5", "project-1", "claude-3", true)
            .unwrap(),
        "https://us-east5-aiplatform.googleapis.com/v1/projects/project-1/locations/us-east5/publishers/anthropic/models/claude-3:streamRawPredict"
    );
}

#[test]
fn the_outage_clock_reads_unix_seconds() {
    let seconds = SystemOutageClock.now_unix_seconds();
    let now = num_traits::cast::<i64, f64>(Utc::now().timestamp()).unwrap();
    assert!(
        seconds.sub(now).abs() < 5.0_f64,
        "{seconds} is not near {now}"
    );
}

#[tokio::test]
async fn daily_metrics_cache_reads_and_writes_the_usage_cache() {
    let logging = logging(vec![AlertType::DailyReports]);
    let cache = DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    };
    let one = Json::Number(Number::from(1_u8));
    cache.set("stamp", &one).await;
    assert_eq!(cache.get("stamp").await, Some(one));
    cache
        .set_many(&[
            ("first".to_owned(), Json::Text("a".to_owned())),
            ("second".to_owned(), Json::Text("b".to_owned())),
        ])
        .await;
    let keys = [
        "first".to_owned(),
        "missing".to_owned(),
        "second".to_owned(),
    ];
    assert_eq!(
        cache.batch_get(&keys).await,
        Some(vec![
            Some(Json::Text("a".to_owned())),
            None,
            Some(Json::Text("b".to_owned())),
        ])
    );
}

#[tokio::test]
async fn spend_cache_marks_and_reads_sent_keys() {
    let logging = logging(vec![AlertType::SpendReports]);
    let cache = SpendCache {
        cache: logging.internal_usage_cache(),
    };
    assert_eq!(cache.get("weekly_spend_report_sent").await, None);
    cache
        .set("weekly_spend_report_sent", "SENT", 604_800_u64)
        .await;
    assert_eq!(
        cache.get("weekly_spend_report_sent").await.as_deref(),
        Some("SENT")
    );
    let metrics = DailyMetricsCache {
        cache: logging.internal_usage_cache(),
        event: LoggedEvent::Success,
    };
    metrics
        .set("counted", &Json::Number(Number::from(5_u8)))
        .await;
    assert_eq!(cache.get("counted").await.as_deref(), Some("5"));
    metrics.set("nothing", &Json::Null).await;
    assert_eq!(cache.get("nothing").await, None);
}

#[tokio::test]
async fn spend_markers_expire_after_their_ttl() {
    let seconds = clock_at(START_SECONDS);
    let cache = SpendCache {
        cache: logging_at(vec![AlertType::SpendReports], &[], &seconds).internal_usage_cache(),
    };
    cache
        .set("weekly_spend_report_sent", "SENT", 604_800_u64)
        .await;
    seconds.store(605_799.0_f64.to_bits(), Ordering::SeqCst);
    assert_eq!(
        cache.get("weekly_spend_report_sent").await.as_deref(),
        Some("SENT")
    );
    seconds.store(605_801.0_f64.to_bits(), Ordering::SeqCst);
    assert_eq!(cache.get("weekly_spend_report_sent").await, None);
}

#[tokio::test]
async fn spend_sender_queues_the_alert_on_the_runtime() {
    let logging = logging(vec![AlertType::SpendReports]);
    let metadata = IndexMap::new();
    let alert = Alert {
        message: "the weekly report",
        level: AlertLevel::Low,
        alert_type: AlertType::SpendReports,
        alerting_metadata: &metadata,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &metadata,
    };
    SpendSender {
        runtime: logging.slack_alerting(),
    }
    .send_alert(alert)
    .await
    .unwrap();
    let sent = queued(&logging);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, AlertType::SpendReports);
    assert!(sent[0].1.contains("the weekly report"));
}

#[test]
fn the_spend_clock_reads_today() {
    let local = SystemSpendClock.local_date();
    let utc = SystemSpendClock.utc_date();
    let today = Utc::now().date_naive();
    assert_eq!(utc, today);
    assert!(local.signed_duration_since(today).abs() <= TimeDelta::days(1_i64));
}

#[rstest]
#[case::unset(None, 24_u32)]
#[case::set(Some("12"), 12_u32)]
#[case::padded(Some(" 6 "), 6_u32)]
#[case::zero(Some("0"), 0_u32)]
#[case::empty(Some(""), 24_u32)]
#[case::not_a_number(Some("a day"), 24_u32)]
#[case::negative(Some("-5"), 24_u32)]
fn hours_in_a_day_reads_the_environment(#[case] value: Option<&str>, #[case] expected: u32) {
    let mut environment = BTreeMap::new();
    if let Some(text) = value {
        environment.insert("HOURS_IN_A_DAY".to_owned(), text.to_owned());
    }
    assert_eq!(hours_in_a_day(&environment), expected);
}
