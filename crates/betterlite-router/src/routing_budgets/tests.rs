#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::subscriber::set_default;

use async_trait::async_trait;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use chrono::DateTime;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{BudgetError, Filter, Observation, ProviderLookup};
use crate::affinity_claims::identity::AffinityFlag;
use crate::budget_windows::budget::{BudgetPeriod, DeploymentLimits, ProviderBudget, TagBudget};
use crate::budget_windows::service::BudgetWindows;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_affinity::tests::support::{
    Fixture, MODEL_GROUP, fixture, ids, pin, pool, text, user_pin,
};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{NoLimits, Providers, route_context, route_request};
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use crate::static_eligibility::request::RequestFacts;

const PROVIDER: &str = "provider_spend:openai:1d";
const DEPLOYMENT: &str = "deployment_spend:a:1d";
const TAG: &str = "tag_spend:paid:1d";

struct ById;

impl ProviderLookup for ById {
    fn lookup(&self, deployments: &[DeploymentSpec]) -> Vec<Option<String>> {
        deployments
            .iter()
            .map(|row| (row.id() == Some("a")).then(|| "openai".to_owned()))
            .collect()
    }
}

struct Read(SpendRead);

#[async_trait]
impl SpendRedis for Read {
    async fn read_spends(&self, keys: &[String]) -> SpendRead {
        assert_eq!(keys, [PROVIDER, DEPLOYMENT, TAG]);
        self.0.clone()
    }
}

fn windows(limit: Option<Decimal>) -> BudgetWindows {
    let period = Some(BudgetPeriod {
        spec: "1d".to_owned(),
        seconds: Duration::from_hours(24),
    });
    let provider = ProviderBudget {
        budget_limit: limit,
        period: period.clone(),
    };
    let tag = TagBudget {
        max_budget: limit,
        period: period.clone(),
    };
    let deployment = DeploymentLimits {
        model_id: Some("a".to_owned()),
        max_budget: Some(limit.unwrap_or(Decimal::ONE)),
        period,
    };
    BudgetWindows::new(
        Some(IndexMap::from([("openai".to_owned(), provider)])),
        Some(IndexMap::from([("paid".to_owned(), tag)])),
        &[deployment],
    )
}

fn candidates() -> CandidateSet {
    let mut deployments = pool(&["a", "b"]);
    deployments
        .last_mut()
        .unwrap()
        .litellm_params
        .insert("model".to_owned(), text("unresolved"));
    CandidateSet { deployments }
}

#[rstest]
#[case::provider(PROVIDER, 100, 100, &["b"])]
#[case::deployment(DEPLOYMENT, 101, 100, &["b"])]
#[case::tag(TAG, 100, 100, &[])]
#[case::below(PROVIDER, 99, 100, &["a","b"])]
#[case::deployment_below(DEPLOYMENT, 99, 100, &["a","b"])]
#[case::tag_below(TAG, 99, 100, &["a","b"])]
#[case::zero(PROVIDER, 1, 0, &["a","b"])]
#[case::zero_deployment(DEPLOYMENT, 1, 0, &["a","b"])]
#[case::zero_tag(TAG, 1, 0, &["a","b"])]
#[case::missing("other", 100, 100, &["a","b"])]
#[case::failed("", 100, 100, &["a","b"])]
#[tokio::test]
async fn routing_budgets_behaviors(
    #[case] key: &str,
    #[case] amount: i64,
    #[case] maximum: i64,
    #[case] expected: &[&str],
) {
    let output = Capture::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_writer(move || writer.clone())
        .finish();
    let _guard = set_default(subscriber);
    let limit = Decimal::new(maximum, 20);
    let spend = Decimal::new(amount, 20);
    let read = Read(if key.is_empty() {
        SpendRead::Failed
    } else {
        SpendRead::Values(BTreeMap::from([(key.to_owned(), Some(spend))]))
    });
    let recorded = Mutex::new(Vec::new());
    let mut registry = CallbackRegistry::new(1);
    let logger = CallbackIdentity {
        class_name: "PrometheusLogger".to_owned(),
        attributes: IndexMap::new(),
    };
    let _registration = registry.register(logger, CallbackSink::Tracing, CallbackList::Callbacks);
    let observer = Observation {
        registry: &registry,
        record: &|name, used, cap| recorded.lock().unwrap().push((name.to_owned(), used, cap)),
    };
    let policy = Filter {
        windows: &windows(Some(limit)),
        cache: &read,
        providers: &ById,
        observer: Some(observer),
    };
    let mut pool = candidates();
    pool.deployments
        .last_mut()
        .unwrap()
        .litellm_params
        .insert("api_key".to_owned(), text("sk-hidden"));
    let result = policy
        .filter(pool, &["unknown".to_owned(), "paid".to_owned()])
        .await;
    if expected.is_empty() {
        assert!(matches!(result, Err(BudgetError::Exceeded)));
    } else {
        assert_eq!(ids(&result.unwrap().deployments), expected);
    }
    let logs = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("provider could not be resolved"));
    assert!(!logs.contains("sk-hidden"));
    assert_eq!(logs.contains("budget read unavailable"), key.is_empty());
    let used = if key == PROVIDER {
        spend
    } else {
        Decimal::ZERO
    };
    assert_eq!(
        *recorded.lock().unwrap(),
        [("openai".to_owned(), used, limit)]
    );
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("budget log capture was poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Pending;

#[async_trait]
impl SpendRedis for Pending {
    async fn read_spends(&self, _keys: &[String]) -> SpendRead {
        pending().await
    }
}

#[tokio::test]
async fn routing_budgets_boundaries() {
    let mut policy = Filter {
        windows: &windows(None),
        cache: &Pending,
        providers: &ById,
        observer: None,
    };
    let empty = CandidateSet::default();
    assert_eq!(policy.filter(empty.clone(), &[]).await.unwrap(), empty);
    assert!(policy.filter(candidates(), &[]).now_or_never().is_none());
    let failed = Read(SpendRead::Failed);
    policy.cache = &failed;
    assert_eq!(
        ids(&policy
            .filter(candidates(), &["paid".to_owned()])
            .await
            .unwrap()
            .deployments),
        ["b"]
    );
    let only = CandidateSet {
        deployments: pool(&["a"]),
    };
    let error = policy.filter(only, &["paid".to_owned()]).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "No deployments available - crossed budget"
    );
    let off = BudgetWindows::default();
    policy.windows = &off;
    assert_eq!(
        policy.filter(candidates(), &[]).await.unwrap(),
        candidates()
    );
}

struct Pinned(Fixture);
impl RouteServices for Pinned {
    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        Some(&self.0.service)
    }
}

#[tokio::test]
async fn budget_precedes_affinity() {
    let services = Pinned(fixture(&[AffinityFlag::Deployment]));
    services.0.seed(&user_pin("key"), &pin("a"), 600);
    let facts = RequestFacts::default();
    let request = route_request(MODEL_GROUP, &facts);
    let kwargs =
        serde_json::from_str(r#"{"metadata":{"user_api_key_hash":"key","tags":["paid"]}}"#)
            .unwrap();
    let mut route = route_context(&request, &services, &NoLimits, &Providers::Unknown);
    route.policy.prompt.request_kwargs = Some(&kwargs);
    let read = Read(SpendRead::Values(BTreeMap::from([(
        DEPLOYMENT.to_owned(),
        Some(Decimal::ONE),
    )])));
    let database = TimeZoneDatabase::none();
    let mut policy = Filter {
        windows: &BudgetWindows::default(),
        cache: &read,
        providers: &ById,
        observer: None,
    };
    let pinned = policy
        .apply(candidates(), &route, DateTime::UNIX_EPOCH, &database)
        .await
        .unwrap();
    assert_eq!(ids(&pinned.deployments), ["a"]);
    let limits = windows(Some(Decimal::ONE));
    policy.windows = &limits;
    let result = policy
        .apply(candidates(), &route, DateTime::UNIX_EPOCH, &database)
        .await
        .unwrap();
    assert_eq!(ids(&result.deployments), ["b"]);
}
