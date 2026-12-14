#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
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
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use chrono::DateTime;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{BudgetError, Filter, Observation};
use crate::affinity_claims::identity::AffinityFlag;
use crate::budget_windows::budget::{BudgetPeriod, DeploymentLimits, ProviderBudget, TagBudget};
use crate::budget_windows::service::BudgetWindows;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_affinity::tests::support::{
    Fixture, MODEL_GROUP, fixture, ids, pin, pool, text, user_pin,
};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{NoLimits, Providers, route_context, route_request};
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use crate::static_eligibility::request::RequestFacts;

const PROVIDER: &str = "provider_spend:openai:1d";
const DEPLOYMENT: &str = "deployment_spend:a:1d";
const TAG: &str = "tag_spend:paid:1d";

#[derive(Default)]
struct Sources {
    catalog: ModelCatalog,
    names: BTreeSet<String>,
    custom: BTreeSet<String>,
    environment: BTreeMap<String, String>,
}

impl Sources {
    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.names,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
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
    let sources = Sources::default();
    let policy = Filter {
        windows: &windows(Some(limit)),
        cache: &read,
        resolution: sources.resolution(),
        selection: ProxySelection::default(),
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
    let sources = Sources::default();
    let mut policy = Filter {
        windows: &windows(None),
        cache: &Pending,
        resolution: sources.resolution(),
        selection: ProxySelection::default(),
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
    let sources = Sources::default();
    let mut policy = Filter {
        windows: &BudgetWindows::default(),
        cache: &read,
        resolution: sources.resolution(),
        selection: ProxySelection::default(),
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

#[rstest]
#[case::proxy(
    "openai/gpt-4o",
    "use_litellm_proxy",
    Json::Bool(true),
    "litellm_proxy"
)]
#[case::oauth("other", "custom_llm_provider", text("chatgpt"), "chatgpt")]
#[case::custom("vendor/chat", "use_litellm_proxy", Json::Bool(false), "vendor")]
#[case::endpoint("other", "api_base", text("https://api.groq.com/openai/v1"), "groq")]
#[case::before_inference("*", "api_base", text("https://api.groq.com/openai/v1"), "groq")]
fn routing_budgets_identity(
    #[case] model: &str,
    #[case] key: &str,
    #[case] value: Json,
    #[case] expected: &str,
) {
    let mut sources = Sources::default();
    sources.custom.insert("vendor".to_owned());
    let policy = Filter {
        windows: &windows(Some(Decimal::ONE)),
        cache: &Pending,
        resolution: sources.resolution(),
        selection: ProxySelection::default(),
        observer: None,
    };
    let mut deployments = pool(&["a"]);
    let params = &mut deployments.first_mut().unwrap().litellm_params;
    params.insert("model".to_owned(), text(model));
    params.insert(
        "api_base".to_owned(),
        text("https://api.groq.com/openai/v1"),
    );
    params.insert(key.to_owned(), value);
    let plan = policy.plan(&CandidateSet { deployments }, &[]);
    assert_eq!(plan.deployment_providers, [Some(expected.to_owned())]);
}
