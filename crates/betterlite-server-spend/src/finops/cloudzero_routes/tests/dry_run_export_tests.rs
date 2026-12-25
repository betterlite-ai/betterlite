#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::cloudzero_endpoints::CloudZeroExportResponse;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::support::{
    FakeCloudZero, admin, call, decimal, empty_export, number, post_request, row, viewer,
};
use crate::finops::cloudzero::schedule::dry_run::{DryRunExport, DryRunSummary};
use crate::finops::cloudzero::schedule::error::CloudZeroExportError;
use crate::finops::cloudzero_routes::backend::CloudZeroRunError;
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

fn preview() -> DryRunExport {
    DryRunExport {
        usage_data: vec![row(&[
            ("spend", decimal("1.5")),
            ("prompt_tokens", number(2)),
        ])],
        cbf_data: vec![row(&[
            ("cost/cost", decimal("0.15")),
            ("usage/amount", number(3)),
        ])],
        summary: DryRunSummary {
            total_records: 1,
            total_cost: Decimal::new(15, 2),
            total_tokens: 3,
            unique_accounts: 1,
            unique_services: 1,
        },
    }
}

#[tokio::test]
async fn dry_run_export_serializes_the_preview() {
    let fake = FakeCloudZero::default().with_dry_run(preview());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: CloudZeroExportResponse = reply.json();
    assert_eq!(
        answer.message,
        "CloudZero dry run export completed successfully."
    );
    assert_eq!(answer.status, "success");
    assert_eq!(answer.records_exported, None);
    let summary = answer.summary.expect("a summary");
    let data = answer.dry_run_data.expect("preview data");
    let Json::Object(fields) = &data else {
        panic!("the preview data is an object");
    };
    assert_eq!(fields.get("summary"), Some(&summary));
    let Json::List(usage) = fields.get("usage_data").expect("usage data") else {
        panic!("usage data is a list");
    };
    assert_eq!(usage.len(), 1);
    let Json::List(cbf) = fields.get("cbf_data").expect("cbf data") else {
        panic!("cbf data is a list");
    };
    assert_eq!(cbf.len(), 1);
}

#[tokio::test]
async fn dry_run_export_passes_the_limit_to_the_logger() {
    let fake = FakeCloudZero::default().with_dry_run(preview());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/dry-run", Some(admin()), r#"{"limit": 7}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(fake.limits(), vec![Some(7)]);
}

#[tokio::test]
async fn dry_run_export_passes_no_limit_when_absent() {
    let fake = FakeCloudZero::default().with_dry_run(empty_export());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(fake.limits(), vec![None]);
}

#[tokio::test]
async fn dry_run_export_wraps_a_logger_failure() {
    let fake = FakeCloudZero::default().with_dry_run_error(CloudZeroRunError::Export(Box::new(
        CloudZeroExportError::WindowOutOfRange,
    )));
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail(),
        "Failed to perform CloudZero dry run export: the export window is outside the supported date range"
    );
}

#[tokio::test]
async fn dry_run_export_forbids_an_admin_view_caller() {
    let fake = FakeCloudZero::default().with_dry_run(preview());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/dry-run", Some(viewer()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(fake.limits().is_empty());
}

#[tokio::test]
async fn dry_run_export_wraps_a_missing_database() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(
        &state,
        post_request("/cloudzero/dry-run", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .detail()
            .starts_with("Failed to perform CloudZero dry run export: DB not connected.")
    );
}
