#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_analytics::canonical_date::{PublicError, PublicErrorDetail};
use betterlite_analytics::daily_metrics::SpendMetrics;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::daily_activity_contracts::{DailyActivityScope, DailyActivityScopeInput};
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::subscriber::set_default;

use crate::aggregate_activity_routes::error::{RouteKind, render, scope_failure};
use crate::aggregate_activity_routes::fold::{MetricsError, search_rows, sum_metrics};
use crate::aggregate_activity_routes::query::entity_params;
use crate::aggregate_activity_routes::state::ActivityReports as _;
use crate::aggregate_activity_routes::testing::parse_query;
use crate::aggregate_activity_routes::{TEAM_AGGREGATED_DESCRIPTION, USER_AGGREGATED_DESCRIPTION};
use crate::daily_activity_common::DailyActivityScopeError;
use crate::daily_activity_common::dependencies::daily_activity_dependencies;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams,
};
use crate::daily_activity_scopes::query::{TeamQueryParams, UserQueryParams};
use crate::daily_activity_scopes::resolvers::Entity;

use support::{
    BROKEN_DATES, Database, FakeReports, KeyRowBody, LONG_RANGE, RANGE, REVERSED_RANGE,
    SEARCH_SEED, SearchBody, TEAM_SEED, a_page, aggregated_replies, aggregated_reply, amount, app,
    app_without_database, caller, capture_logs, daily, database_app, error_message, get,
    key_metadata, keyless_caller, merged_app, numbered_metrics, page_of, post, resolved_user_scope,
    search_replies, search_reply, unauthenticated_statuses, validation_issues, zero_metrics,
};

include!("tests/routes.rs");
include!("tests/search.rs");
include!("tests/sum.rs");
include!("tests/failure.rs");
include!("tests/corpus.rs");
