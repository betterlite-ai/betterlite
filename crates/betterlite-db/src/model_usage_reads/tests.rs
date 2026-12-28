#![cfg(test)]

use std::sync::Arc;

use rust_decimal::Decimal;

use crate::model_usage::tests::postgres::ModelUsageCase;
use crate::model_usage_reads::postgres::PostgresModelUsageReads;
use crate::model_usage_reads::{
    DailyDeploymentUsage, DateUsage, Deployment, DeploymentUsage, ModelUsageReads as _, TaskUsage,
    UsageSums, UsageWindow,
};

// one row on each side of the window, two providers behind the chat group, and one deployment under two task types
const SEED_SQL: &str = r#"INSERT INTO "LiteLLM_DailyModelUsage" (date, model_group, model, custom_llm_provider, task_type, spend, prompt_tokens, completion_tokens, request_count, successful_requests, failed_requests, updated_at) VALUES
('2026-01-09', 'chat', 'gpt-4o', 'openai', 'classification', 9.0, 900, 90, 9, 9, 0, now()),
('2026-01-10', 'chat', 'gpt-4o', 'openai', 'classification', 1.5, 100, 10, 2, 2, 0, now()),
('2026-01-10', 'chat', 'gpt-4o', 'openai', 'code_generation', 0.5, 50, 5, 1, 0, 1, now()),
('2026-01-10', 'chat', 'gpt-4o', 'azure', 'classification', 2.0, 200, 20, 4, 3, 1, now()),
('2026-01-11', 'chat', 'gpt-4o', 'openai', 'classification', 0.25, 30, 3, 1, 1, 0, now()),
('2026-01-11', 'embed', 'text-embedding-3', 'openai', 'custom-work', 0.125, 40, 0, 5, 5, 0, now()),
('2026-01-12', 'chat', 'gpt-4o', 'openai', 'classification', 7.0, 700, 70, 7, 7, 0, now())"#;

fn window(start: &str, end: &str) -> UsageWindow {
    UsageWindow {
        start: start.to_owned(),
        end: end.to_owned(),
    }
}

fn deployment(model_group: &str, model: &str, provider: &str) -> Deployment {
    Deployment {
        model_group: model_group.to_owned(),
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
    }
}

fn sums(spend: Decimal, tokens: (i64, i64), counts: (i64, i64, i64)) -> UsageSums {
    UsageSums {
        spend,
        prompt_tokens: tokens.0,
        completion_tokens: tokens.1,
        request_count: counts.0,
        successful_requests: counts.1,
        failed_requests: counts.2,
    }
}

fn openai_chat() -> Deployment {
    deployment("chat", "gpt-4o", "openai")
}

async fn seeded() -> (ModelUsageCase, PostgresModelUsageReads) {
    let case = ModelUsageCase::new().await;
    case.execute(SEED_SQL).await;
    let reads = PostgresModelUsageReads {
        store: Arc::new(case.store.clone()),
    };
    (case, reads)
}

#[tokio::test]
async fn the_deployment_read_sums_each_triple_inside_the_window() {
    let (case, reads) = seeded().await;
    let rows = reads
        .by_deployment(&window("2026-01-10", "2026-01-11"))
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            DeploymentUsage {
                deployment: deployment("chat", "gpt-4o", "azure"),
                sums: sums(Decimal::new(2, 0), (200, 20), (4, 3, 1)),
            },
            DeploymentUsage {
                deployment: openai_chat(),
                sums: sums(Decimal::new(225, 2), (180, 18), (4, 3, 1)),
            },
            DeploymentUsage {
                deployment: deployment("embed", "text-embedding-3", "openai"),
                sums: sums(Decimal::new(125, 3), (40, 0), (5, 5, 0)),
            },
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn the_daily_read_keeps_only_the_listed_triples_in_date_order() {
    let (case, reads) = seeded().await;
    // each column of the azure chat row is listed somewhere, so only a filter on the whole triple leaves it out
    let listed = [
        openai_chat(),
        deployment("embed", "text-embedding-3", "azure"),
    ];
    let rows = reads
        .daily_by_deployment(&window("2026-01-10", "2026-01-11"), &listed)
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            DailyDeploymentUsage {
                date: "2026-01-10".to_owned(),
                usage: DeploymentUsage {
                    deployment: openai_chat(),
                    sums: sums(Decimal::new(2, 0), (150, 15), (3, 2, 1)),
                },
            },
            DailyDeploymentUsage {
                date: "2026-01-11".to_owned(),
                usage: DeploymentUsage {
                    deployment: openai_chat(),
                    sums: sums(Decimal::new(25, 2), (30, 3), (1, 1, 0)),
                },
            },
        ]
    );
    let none = reads
        .daily_by_deployment(&window("2026-01-10", "2026-01-11"), &[])
        .await
        .unwrap();
    assert_eq!(none, Vec::<DailyDeploymentUsage>::new());
    case.close().await;
}

#[tokio::test]
async fn the_date_read_sums_every_model_of_each_day_in_date_order() {
    let (case, reads) = seeded().await;
    let rows = reads
        .by_date(&window("2026-01-10", "2026-01-11"))
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            DateUsage {
                date: "2026-01-10".to_owned(),
                sums: sums(Decimal::new(4, 0), (350, 35), (7, 5, 2)),
            },
            DateUsage {
                date: "2026-01-11".to_owned(),
                sums: sums(Decimal::new(375, 3), (70, 3), (6, 6, 0)),
            },
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn the_task_read_groups_by_task_type_and_triple() {
    let (case, reads) = seeded().await;
    let rows = reads
        .by_task(&window("2026-01-10", "2026-01-11"))
        .await
        .unwrap();
    let task = |task_type: &str, deployment: Deployment, sums: UsageSums| TaskUsage {
        task_type: task_type.to_owned(),
        usage: DeploymentUsage { deployment, sums },
    };
    assert_eq!(
        rows,
        [
            task(
                "classification",
                deployment("chat", "gpt-4o", "azure"),
                sums(Decimal::new(2, 0), (200, 20), (4, 3, 1))
            ),
            task(
                "classification",
                openai_chat(),
                sums(Decimal::new(175, 2), (130, 13), (3, 3, 0))
            ),
            task(
                "code_generation",
                openai_chat(),
                sums(Decimal::new(5, 1), (50, 5), (1, 0, 1))
            ),
            task(
                "custom-work",
                deployment("embed", "text-embedding-3", "openai"),
                sums(Decimal::new(125, 3), (40, 0), (5, 5, 0))
            ),
        ]
    );
    case.close().await;
}

#[tokio::test]
async fn a_window_without_rows_reads_nothing_from_any_group() {
    let (case, reads) = seeded().await;
    let empty = window("2027-01-01", "2027-01-31");
    assert_eq!(
        reads.by_deployment(&empty).await.unwrap(),
        Vec::<DeploymentUsage>::new()
    );
    assert_eq!(
        reads.by_date(&empty).await.unwrap(),
        Vec::<DateUsage>::new()
    );
    assert_eq!(
        reads.by_task(&empty).await.unwrap(),
        Vec::<TaskUsage>::new()
    );
    let single_day = reads
        .by_date(&window("2026-01-12", "2026-01-12"))
        .await
        .unwrap();
    assert_eq!(
        single_day,
        [DateUsage {
            date: "2026-01-12".to_owned(),
            sums: sums(Decimal::new(7, 0), (700, 70), (7, 7, 0)),
        }]
    );
    case.close().await;
}

#[tokio::test]
async fn a_spend_sum_keeps_the_float_it_was_read_as() {
    let case = ModelUsageCase::new().await;
    case.execute(r#"INSERT INTO "LiteLLM_DailyModelUsage" (date, model_group, model, custom_llm_provider, task_type, spend, prompt_tokens, completion_tokens, request_count, successful_requests, failed_requests, updated_at) VALUES
('2026-01-10', 'chat', 'gpt-4o', 'openai', 'classification', 0.1, 1, 1, 1, 1, 0, now()),
('2026-01-10', 'chat', 'gpt-4o', 'openai', 'translation', 0.2, 1, 1, 1, 1, 0, now())"#)
        .await;
    let reads = PostgresModelUsageReads {
        store: Arc::new(case.store.clone()),
    };
    let rows = reads
        .by_date(&window("2026-01-10", "2026-01-10"))
        .await
        .unwrap();
    let float_sum = Decimal::from_f64_retain(0.300_000_000_000_000_04).unwrap();
    assert_eq!(rows[0].sums.spend, float_sum);
    assert_ne!(rows[0].sums.spend, Decimal::new(3, 1));
    case.close().await;
}
