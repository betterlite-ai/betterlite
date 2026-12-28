#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::subscriber::set_default;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{BudgetExceeded, BudgetObserver, Filter, ProviderLookup, WindowSource};
use crate::budget_windows::budget::{BudgetPeriod, DeploymentLimits, ProviderBudget, TagBudget};
use crate::budget_windows::service::BudgetWindows;
use crate::deployment_affinity::tests::support::{ids, pool, text};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};

const PROVIDER: &str = "provider_spend:openai:1d";
const DEPLOYMENT: &str = "deployment_spend:a:1d";
const TAG: &str = "tag_spend:paid:1d";

// deployment a is an openai one and every other provider stays unresolved
pub(crate) struct ById;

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

// an openai provider budget, a paid tag budget and a deployment a budget, each over one day
pub(crate) fn windows(limit: Option<Decimal>) -> BudgetWindows {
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
    let recorded = Recorded::default();
    let policy = Filter {
        windows: Arc::new(windows(Some(limit))),
        cache: &read,
        providers: &ById,
        observer: Some(&recorded),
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
        assert_eq!(result, Err(BudgetExceeded));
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
        *recorded.0.lock().unwrap(),
        [("openai".to_owned(), used, limit)]
    );
}

// every provider row the filter judges, in the order it judged them
#[derive(Default)]
struct Recorded(Mutex<Vec<(String, Decimal, Decimal)>>);

impl BudgetObserver for Recorded {
    fn provider_budget(&self, provider: &str, spend: Decimal, limit: Decimal) {
        self.0
            .lock()
            .unwrap()
            .push((provider.to_owned(), spend, limit));
    }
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
        windows: Arc::new(windows(None)),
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
    policy.windows = Arc::new(off);
    assert_eq!(
        policy.filter(candidates(), &[]).await.unwrap(),
        candidates()
    );
}

#[test]
fn plain_window_source_copies_every_tier_into_the_snapshot() {
    let mut configured = windows(Some(Decimal::TWO));
    let source: &dyn WindowSource = &configured;
    let snapshot = source.snapshot();
    configured.unregister_deployment_budget("a");
    assert!(configured.deployment.is_none());
    assert_eq!(*snapshot, windows(Some(Decimal::TWO)));
}

#[tokio::test]
async fn callback_filter_reads_the_live_windows_once_per_call() {
    let source = ArcSwap::from_pointee(windows(Some(Decimal::ONE)));
    let spend = Read(SpendRead::Values(BTreeMap::from([(
        DEPLOYMENT.to_owned(),
        Some(Decimal::ONE),
    )])));
    let stage: Filter<'_, &dyn WindowSource> = Filter {
        windows: &source,
        providers: &ById,
        cache: &spend,
        observer: None,
    };
    let tags = ["paid".to_owned()];
    let kept = stage.filter(candidates(), &tags).await.unwrap();
    assert_eq!(ids(&kept.deployments), ["b"]);
    source.store(Arc::default());
    let updated = stage.filter(candidates(), &tags).await.unwrap();
    assert_eq!(updated, candidates());
}
