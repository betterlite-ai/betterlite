use std::collections::BTreeMap;
use std::ops::{Div as _, Mul as _};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_server_guardrails::guardrails::usage_projections::{
    aggregation::{UsageUnitKey, by, sum_counter_units, sum_tracked_cost, sum_untracked_units},
    fields::{guardrail_attrs, guardrail_provider, guardrail_type},
    metrics::{MetricTotals, aggregate_daily_metrics, chart_from_metrics, prev_fail_rates},
    overview::{UsageAggregates, guardrail_overview_rows, policy_overview_rows},
    records::{GuardrailRecord, PolicyRecord, UsageCounterRow, UsageMetricRow},
    response::UsageOverviewResponse,
    status::{status_from_fail_rate, trend_from_comparison},
};
use rust_decimal::Decimal;

use super::models::{Cost, DailyPoint, UsageDetailResponse, UsageUnitsDailyPoint};

pub(super) enum Catalog {
    Guardrails(Vec<GuardrailRecord>),
    Policies(Vec<PolicyRecord>),
}

#[derive(Default)]
pub(super) struct Periods {
    pub(super) current: Vec<UsageMetricRow>,
    pub(super) previous: Vec<UsageMetricRow>,
    pub(super) dates: Vec<String>,
    pub(super) units: Vec<UsageCounterRow>,
}

#[derive(Default)]
struct Counts {
    requests: i64,
    blocked: i64,
}

impl Counts {
    fn sum(totals: &BTreeMap<String, MetricTotals>) -> Self {
        let mut counts = Self::default();
        for row in totals.values() {
            counts.requests = counts.requests.saturating_add(row.requests);
            counts.blocked = counts.blocked.saturating_add(row.blocked);
        }
        counts
    }

    fn fail_rate(&self) -> f64 {
        if self.requests == 0 {
            return 0.0;
        }
        percent(self.blocked, self.requests)
    }
}

fn percent(part: i64, total: i64) -> f64 {
    100.0_f64
        .mul(Decimal::from(part).as_f64())
        .div(Decimal::from(total).as_f64())
}

pub(super) fn rounded(rate: f64, places: u32) -> f64 {
    let Some(exact) = Decimal::from_f64_retain(rate) else {
        return rate;
    };
    exact.round_dp(places).as_f64()
}

impl Periods {
    pub(super) fn overview(&self, catalog: &Catalog) -> UsageOverviewResponse {
        let key = UsageUnitKey::Guardrail;
        let counters = |rows: &[&UsageCounterRow]| sum_counter_units(rows, |row| row.units);
        let aggregate = UsageAggregates {
            metrics: aggregate_daily_metrics(&self.current),
            previous_rates: prev_fail_rates(&self.previous),
            units: by(&self.units, key, counters),
            costs: by(&self.units, key, sum_tracked_cost),
            untracked: by(&self.units, key, sum_untracked_units),
        };
        let totals = Counts::sum(&aggregate.metrics);
        let pass_rate = if totals.requests == 0 {
            100.0_f64
        } else {
            rounded(
                percent(
                    totals.requests.saturating_sub(totals.blocked),
                    totals.requests,
                ),
                1,
            )
        };
        let units: Vec<_> = self.units.iter().collect();
        UsageOverviewResponse {
            rows: match catalog {
                Catalog::Guardrails(rows) => guardrail_overview_rows(rows, &aggregate),
                Catalog::Policies(rows) => policy_overview_rows(rows, &aggregate),
            },
            chart: chart_from_metrics(&self.current),
            total_requests: totals.requests,
            total_blocked: totals.blocked,
            pass_rate,
            total_usage_units: counters(&units),
            total_cost: sum_tracked_cost(&units),
            total_untracked_usage_units: sum_untracked_units(&units),
        }
    }

    fn daily(&self) -> Vec<UsageUnitsDailyPoint> {
        let mut groups: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for (day, row) in self.dates.iter().zip(&self.units) {
            groups.entry(day).or_default().push(row);
        }
        groups
            .into_iter()
            .map(|(day, rows)| UsageUnitsDailyPoint {
                date: day.to_owned(),
                units: sum_counter_units(&rows, |row| row.units),
                cost: Cost(sum_tracked_cost(&rows)),
            })
            .collect()
    }

    fn chart(&self) -> Vec<DailyPoint> {
        chart_from_metrics(&self.current)
            .into_iter()
            .map(|point| DailyPoint {
                date: point.date,
                passed: point.passed,
                blocked: point.blocked,
                score: (),
            })
            .collect()
    }

    pub(super) fn detail(&self, record: &GuardrailRecord) -> UsageDetailResponse {
        let totals = Counts::sum(&aggregate_daily_metrics(&self.current));
        let fail = totals.fail_rate();
        let previous = Counts::sum(&aggregate_daily_metrics(&self.previous)).fail_rate();
        let (guardrail_id, guardrail_name) = guardrail_attrs(record);
        let rows = &self.units;
        let counters = |group: &[&UsageCounterRow]| sum_counter_units(group, |row| row.units);
        let units: Vec<_> = rows.iter().collect();
        let costs = |group: &[&UsageCounterRow]| Cost(sum_tracked_cost(group));
        let team = UsageUnitKey::Team;
        let key = UsageUnitKey::Key;
        UsageDetailResponse {
            guardrail_id,
            guardrail_name,
            kind: guardrail_type(record),
            provider: guardrail_provider(record),
            requests_evaluated: totals.requests,
            fail_rate: rounded(fail, 1),
            avg_score: (),
            avg_latency: (),
            status: status_from_fail_rate(fail),
            trend: trend_from_comparison(fail, previous),
            description: description(record),
            time_series: self.chart(),
            usage_units: counters(&units),
            usage_units_daily: self.daily(),
            usage_units_by_team: by(rows, team, counters),
            usage_units_by_key: by(rows, key, counters),
            cost: costs(&units),
            cost_by_unit: by(rows, UsageUnitKey::Counter, costs),
            cost_by_team: by(rows, team, costs),
            cost_by_key: by(rows, key, costs),
            untracked_usage_units: sum_untracked_units(&units),
            untracked_usage_units_by_team: by(rows, team, sum_untracked_units),
            untracked_usage_units_by_key: by(rows, key, sum_untracked_units),
        }
    }
}

fn description(record: &GuardrailRecord) -> Option<String> {
    let GuardrailValue::Text(text) = record.guardrail_info.as_ref()?.0.get("description")? else {
        return None;
    };
    Some(text.clone())
}
