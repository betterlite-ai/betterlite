use std::cmp::Reverse;

use betterlite_db::model_usage::catalog::load_model_insight_tasks;
use betterlite_db::model_usage_reads::{Deployment, ModelUsageReads, TaskUsage, UsageWindow};
use indexmap::IndexMap;
use indexmap::map::Entry;
use rust_decimal::Decimal;

use super::error::ModelInsightsError;
use super::insights::rank_value;
use super::query::Metric;
use super::wire::{ModelInsightTaskSummary, ModelInsightTasksResponse};

// _UNCATEGORIZED_TASK's label and category, for a task type the catalog does not list
const UNCATEGORIZED_LABEL: &str = "Uncategorized";
const UNCATEGORIZED_CATEGORY: &str = "General";

struct TaskTotal {
    total: Decimal,
    leader_value: Decimal,
    leader: Deployment,
}

// get_model_insight_tasks: the rows grouped by task type and deployment, summarized per task type
pub(crate) async fn respond(
    reads: &dyn ModelUsageReads,
    window: UsageWindow,
    metric: Metric,
) -> Result<ModelInsightTasksResponse, ModelInsightsError> {
    let rows = reads.by_task(&window).await?;
    Ok(ModelInsightTasksResponse {
        tasks: summarize(rows, metric)?,
        start_date: window.start,
        end_date: window.end,
    })
}

// _summarize_tasks: each task's share of the grand total, its leader and provider, ordered by total with ties in first-seen order
fn summarize(
    rows: Vec<TaskUsage>,
    metric: Metric,
) -> Result<Vec<ModelInsightTaskSummary>, ModelInsightsError> {
    let totals = task_totals(rows, metric)?;
    let mut grand = Decimal::ZERO;
    for task in totals.values() {
        grand = grand
            .checked_add(task.total)
            .ok_or(ModelInsightsError::Overflow)?;
    }
    let catalog = load_model_insight_tasks();
    let mut summaries = Vec::with_capacity(totals.len());
    for (task_type, task) in totals {
        let share = if grand.is_zero() {
            Decimal::ZERO
        } else {
            task.total
                .checked_div(grand)
                .and_then(|ratio| ratio.checked_mul(Decimal::ONE_HUNDRED))
                .ok_or(ModelInsightsError::Overflow)?
        };
        let (label, category) = catalog
            .get(task_type.as_str())
            .map_or((UNCATEGORIZED_LABEL, UNCATEGORIZED_CATEGORY), |known| {
                (known.label, known.category)
            });
        summaries.push(ModelInsightTaskSummary {
            task_type,
            label,
            category,
            value: task.total,
            share,
            leader: task.leader.model_group,
            provider: task.leader.custom_llm_provider,
        });
    }
    summaries.sort_by_key(|summary| Reverse(summary.value));
    Ok(summaries)
}

// the rows grouped by task type in first-seen order; Python's max keeps the first row with the highest value as the leader
fn task_totals(
    rows: Vec<TaskUsage>,
    metric: Metric,
) -> Result<IndexMap<String, TaskTotal>, ModelInsightsError> {
    let mut totals: IndexMap<String, TaskTotal> = IndexMap::new();
    for row in rows {
        let value = rank_value(&row.usage.sums, metric)?;
        match totals.entry(row.task_type) {
            Entry::Occupied(mut seen) => {
                let task = seen.get_mut();
                task.total = task
                    .total
                    .checked_add(value)
                    .ok_or(ModelInsightsError::Overflow)?;
                if value > task.leader_value {
                    task.leader_value = value;
                    task.leader = row.usage.deployment;
                }
            }
            Entry::Vacant(first) => {
                first.insert(TaskTotal {
                    total: value,
                    leader_value: value,
                    leader: row.usage.deployment,
                });
            }
        }
    }
    Ok(totals)
}
