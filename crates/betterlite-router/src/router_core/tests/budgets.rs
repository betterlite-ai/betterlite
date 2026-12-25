use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use rust_decimal::Decimal;

use super::caller_arguments;
use super::support::{
    Fixture, NoServices, RequestSetup, deployment, picked, run_route, seeded, text,
};
use crate::affinity_claims::identity::AffinityFlag;
use crate::budget_windows::service::BudgetWindows;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_affinity::tests::support::{
    Fixture as AffinityFixture, pin as affinity_pin, settings as affinity_settings, user_pin,
};
use crate::prompt_affinity::service::PromptAffinity;
use crate::prompt_affinity::tests::support::{
    FakePins, MARKED_MESSAGES, cache_key, json_messages, messages, pin as prompt_pin,
    service as prompt_service,
};
use crate::router_core::attempt::AttemptResult;
use crate::router_core::error::RoutingError;
use crate::router_core::services::RouteServices;
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use crate::routing_budgets::tests::{ById, windows};
use crate::routing_budgets::{BudgetExceeded, BudgetPosition, BudgetStage, Filter};
use crate::strategy_dispatch::strategy::RoutingStrategy;

// the openai provider window of deployment a has spent its whole limit
struct SpentProvider;

#[async_trait]
impl SpendRedis for SpentProvider {
    async fn read_spends(&self, keys: &[String]) -> SpendRead {
        SpendRead::Values(
            keys.iter()
                .map(|key| {
                    (
                        key.clone(),
                        key.starts_with("provider_spend:openai")
                            .then_some(Decimal::ONE),
                    )
                })
                .collect::<BTreeMap<_, _>>(),
        )
    }
}

// a router with the budget callback registered at a position, beside the affinity checks a case pins
struct Budgeted {
    position: Option<BudgetPosition>,
    windows: Arc<BudgetWindows>,
    affinity: Option<DeploymentAffinity>,
    prompt: Option<PromptAffinity>,
}

impl Budgeted {
    fn new(position: Option<BudgetPosition>) -> Self {
        Self {
            position,
            windows: Arc::new(windows(Some(Decimal::ONE))),
            affinity: None,
            prompt: None,
        }
    }
}

impl RouteServices for Budgeted {
    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.affinity.as_ref()
    }

    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        self.prompt.as_ref()
    }

    fn routing_budgets(&self) -> Option<BudgetStage<'_>> {
        Some(BudgetStage {
            filter: Filter {
                windows: Arc::clone(&self.windows),
                cache: Arc::new(SpentProvider),
                providers: Arc::new(ById),
                observer: None,
            },
            position: self.position?,
        })
    }
}

// deployment a pinned for the caller's key, as DeploymentAffinityCheck stores it
fn pinned_to_a(position: Option<BudgetPosition>) -> Budgeted {
    let affinity = AffinityFixture::new(affinity_settings(&[AffinityFlag::Deployment]), &[]);
    affinity.seed(&user_pin("key"), &affinity_pin("a"), 600);
    Budgeted {
        affinity: Some(affinity.service),
        ..Budgeted::new(position)
    }
}

// deployment a cached for the marked prompt, as PromptCachingDeploymentCheck stores it
fn cached_on_a(position: BudgetPosition) -> Budgeted {
    let pins = Arc::new(FakePins::default());
    pins.seed(
        &cache_key(&json_messages(MARKED_MESSAGES), None).unwrap(),
        prompt_pin("a"),
    );
    Budgeted {
        prompt: Some(prompt_service(pins, 2000, false)),
        ..Budgeted::new(Some(position))
    }
}

async fn routed(
    services: &dyn RouteServices,
    setup: &RequestSetup,
) -> Result<AttemptResult, RoutingError> {
    let fixture = Fixture::plain(vec![
        deployment("gpt-4o", "a", &[("model", text("claude-min"))]),
        deployment("gpt-4o", "b", &[("model", text("claude-min"))]),
    ]);
    let mut random = seeded();
    run_route(
        &fixture,
        setup,
        services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
}

fn keyed() -> RequestSetup {
    let mut setup = RequestSetup::new("gpt-4o");
    setup.request_kwargs = Some(caller_arguments());
    setup
}

fn prompted() -> RequestSetup {
    let mut setup = RequestSetup::new("gpt-4o");
    setup.messages = Some(messages(MARKED_MESSAGES));
    setup
}

#[tokio::test]
async fn a_spent_provider_drops_its_deployments_and_keeps_the_others() {
    let result = routed(
        &Budgeted::new(Some(BudgetPosition::AfterAffinity)),
        &keyed(),
    )
    .await;
    assert_eq!(picked(&result.unwrap()), "b");
}

#[tokio::test]
async fn the_default_order_runs_the_budget_after_a_pinned_affinity() {
    let error = routed(&pinned_to_a(Some(BudgetPosition::AfterAffinity)), &keyed())
        .await
        .unwrap_err();
    assert!(matches!(error, RoutingError::Budget(BudgetExceeded)));
    assert_eq!(
        error.to_string(),
        "No deployments available - crossed budget"
    );
}

#[tokio::test]
async fn a_budget_before_the_affinity_check_lets_the_affinity_fall_back() {
    let result = routed(&pinned_to_a(Some(BudgetPosition::BeforeAffinity)), &keyed()).await;
    assert_eq!(picked(&result.unwrap()), "b");
}

#[tokio::test]
async fn a_budget_listed_before_prompt_caching_runs_before_the_prompt_affinity() {
    let before = routed(
        &cached_on_a(BudgetPosition::BeforePromptAffinity),
        &prompted(),
    )
    .await;
    assert_eq!(picked(&before.unwrap()), "b");
    let after = routed(&cached_on_a(BudgetPosition::AfterAffinity), &prompted()).await;
    assert!(matches!(after, Err(RoutingError::Budget(BudgetExceeded))));
}

#[tokio::test]
async fn no_budget_callback_leaves_the_pool_alone() {
    assert!(NoServices.routing_budgets().is_none());
    let result = routed(&pinned_to_a(None), &keyed()).await;
    assert_eq!(picked(&result.unwrap()), "a");
}
