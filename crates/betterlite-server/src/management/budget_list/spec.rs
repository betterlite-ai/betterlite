use std::collections::BTreeMap;
use std::collections::BTreeSet;

use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use crate::list_api::plan::types::ComparisonOp;
use crate::list_api::plan::types::FilterOp;
use crate::list_api::plan::types::FilterSpec;
use crate::list_api::plan::types::FilterType;
use crate::list_api::plan::types::ListSpec;
use crate::list_api::plan::types::SortKey;
use crate::management_envelopes::ProblemDetail;

const SORTABLE: [&str; 6] = [
    "budget_id",
    "max_budget",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "created_at",
];

fn filter(value_type: FilterType, ops: &[FilterOp]) -> FilterSpec {
    FilterSpec {
        value_type,
        ops: ops.iter().copied().collect(),
    }
}

fn budget_filters() -> BTreeMap<String, FilterSpec> {
    BTreeMap::from([
        (
            "budget_duration".to_owned(),
            filter(FilterType::Text, &[FilterOp::In, FilterOp::IsNull]),
        ),
        (
            "max_budget".to_owned(),
            filter(
                FilterType::Money,
                &[
                    FilterOp::Compare(ComparisonOp::Gte),
                    FilterOp::Compare(ComparisonOp::Lte),
                    FilterOp::IsNull,
                ],
            ),
        ),
        (
            "created_at".to_owned(),
            filter(
                FilterType::Timestamp,
                &[
                    FilterOp::Compare(ComparisonOp::Gte),
                    FilterOp::Compare(ComparisonOp::Lte),
                ],
            ),
        ),
    ])
}

pub(crate) fn budgets_list_spec() -> ListSpec {
    ListSpec {
        resource: "budgets".to_owned(),
        sortable: SORTABLE.into_iter().map(str::to_owned).collect(),
        searchable: BTreeSet::from(["budget_id".to_owned()]),
        filters: budget_filters(),
        default_sort: vec![SortKey {
            field: "created_at".to_owned(),
            descending: true,
        }],
        default_page_size: 50,
        max_page_size: 100,
        tiebreaker: "budget_id".to_owned(),
    }
}

pub(crate) fn database_not_connected() -> ProblemDetail {
    ProblemDetail {
        r#type: "urn:litellm:error:database-not-connected".to_owned(),
        title: "Database not connected".to_owned(),
        status: 503,
        detail: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        allowed: None,
    }
}

pub(crate) fn internal_server_error() -> ProblemDetail {
    ProblemDetail {
        r#type: "urn:litellm:error:internal-server-error".to_owned(),
        title: "Internal server error".to_owned(),
        status: 500,
        detail: "Failed to list budgets.".to_owned(),
        allowed: None,
    }
}
