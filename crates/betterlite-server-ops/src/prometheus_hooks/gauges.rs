use std::collections::BTreeMap;

use betterlite_logging::prometheus::budget_gauges::gauge::{
    BudgetGauges, EntityBudgetGauges, GaugeField,
};
use betterlite_logging::prometheus_exporter::{Handle, PrometheusCollectors};

type LabelMap = BTreeMap<String, Vec<String>>;
type EntityGauges = EntityBudgetGauges<Handle>;

// B3882's gauges read their labels from the schema B3875 registered, so the budget setters get the same metric names
#[must_use]
pub fn budget_gauges(collectors: &PrometheusCollectors) -> BudgetGauges<Handle> {
    let labels = &collectors.cached_labels;
    let [team, org, key, user, customer] = entity_gauges(collectors, labels);
    BudgetGauges {
        team,
        org,
        key,
        user,
        customer,
        team_members: gauge_field(
            labels,
            &collectors.litellm_team_members_metric,
            "litellm_team_members_metric",
        ),
        provider_remaining: provider_remaining_gauge(collectors),
    }
}

// RouterBudgetLimiting sets this one gauge on every routed call, so it is built alone
#[must_use]
pub(crate) fn provider_remaining_gauge(collectors: &PrometheusCollectors) -> GaugeField<Handle> {
    gauge_field(
        &collectors.cached_labels,
        &collectors.litellm_provider_remaining_budget_metric, // ast-grep-ignore: no-long-names
        "litellm_provider_remaining_budget_metric",
    )
}

const TEAM_NAMES: [&str; 3] = [
    "litellm_remaining_team_budget_metric",
    "litellm_team_max_budget_metric",
    "litellm_team_budget_remaining_hours_metric",
];
const ORG_NAMES: [&str; 3] = [
    "litellm_remaining_org_budget_metric",
    "litellm_org_max_budget_metric",
    "litellm_org_budget_remaining_hours_metric",
];
const KEY_NAMES: [&str; 3] = [
    "litellm_remaining_api_key_budget_metric",
    "litellm_api_key_max_budget_metric",
    "litellm_api_key_budget_remaining_hours_metric",
];
const USER_NAMES: [&str; 3] = [
    "litellm_remaining_user_budget_metric",
    "litellm_user_max_budget_metric",
    "litellm_user_budget_remaining_hours_metric",
];
const CUSTOMER_NAMES: [&str; 3] = [
    "litellm_remaining_customer_budget_metric",
    "litellm_customer_max_budget_metric",
    "litellm_customer_budget_remaining_hours_metric",
];

fn entity_gauges(collectors: &PrometheusCollectors, labels: &LabelMap) -> [EntityGauges; 5] {
    let table = [
        (
            &collectors.litellm_remaining_team_budget_metric, // ast-grep-ignore: no-long-names
            &collectors.litellm_team_max_budget_metric,
            &collectors.litellm_team_budget_remaining_hours_metric, // ast-grep-ignore: no-long-names
            TEAM_NAMES,
        ),
        (
            &collectors.litellm_remaining_org_budget_metric, // ast-grep-ignore: no-long-names
            &collectors.litellm_org_max_budget_metric,
            &collectors.litellm_org_budget_remaining_hours_metric, // ast-grep-ignore: no-long-names
            ORG_NAMES,
        ),
        (
            &collectors.litellm_remaining_api_key_budget_metric, // ast-grep-ignore: no-long-names
            &collectors.litellm_api_key_max_budget_metric,       // ast-grep-ignore: no-long-names
            &collectors.litellm_api_key_budget_remaining_hours_metric, // ast-grep-ignore: no-long-names
            KEY_NAMES,
        ),
        (
            &collectors.litellm_remaining_user_budget_metric, // ast-grep-ignore: no-long-names
            &collectors.litellm_user_max_budget_metric,
            &collectors.litellm_user_budget_remaining_hours_metric, // ast-grep-ignore: no-long-names
            USER_NAMES,
        ),
        (
            &collectors.litellm_remaining_customer_budget_metric, // ast-grep-ignore: no-long-names
            &collectors.litellm_customer_max_budget_metric,       // ast-grep-ignore: no-long-names
            &collectors.litellm_customer_budget_remaining_hours_metric, // ast-grep-ignore: no-long-names
            CUSTOMER_NAMES,
        ),
    ];
    table.map(|(remaining, max, hours, names)| entity(labels, remaining, max, hours, names))
}

fn entity(
    labels: &LabelMap,
    remaining: &Handle,
    max: &Handle,
    remaining_hours: &Handle,
    names: [&'static str; 3],
) -> EntityGauges {
    let [remaining_name, max_name, hours_name] = names;
    EntityBudgetGauges {
        remaining: gauge_field(labels, remaining, remaining_name),
        max: gauge_field(labels, max, max_name),
        remaining_hours: gauge_field(labels, remaining_hours, hours_name),
    }
}

fn gauge_field(
    labels: &LabelMap,
    collector: &Handle,
    metric_name: &'static str,
) -> GaugeField<Handle> {
    GaugeField {
        metric_name,
        supported_labels: labels.get(metric_name).cloned().unwrap_or_default(),
        collector: collector.clone(),
    }
}
