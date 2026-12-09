use std::collections::BTreeMap;

use betterlite_db::daily_activity_repository::{
    USAGE_CACHE_LEAKAGE_KEYS_MAX, USAGE_MODEL_TOP_KEYS_MAX,
};
use betterlite_db::daily_activity_sql::USAGE_KEY_PAGE_MAX;
use betterlite_server_management::user_activity::query::{QueryIssue, issue};

use crate::daily_activity_routes::entity_query::entity_query;
use crate::daily_activity_routes::error::FailureLine;
use crate::daily_activity_routes::pydantic::{flag, integer};
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

const KEY_PAGE_DEFAULT: i64 = 50;
const MODEL_TOP_KEYS_DEFAULT: i64 = 5;
const CACHE_LEAKAGE_DEFAULT: i64 = 20;

const REQUIRED_MESSAGE: &str = "Field required";
const SHORT_MESSAGE: &str = "String should have at least 1 character";

const OFFSET_BOUNDS: Bounds = Bounds {
    minimum: 0,
    maximum: i64::MAX,
};

const KEY_PAGE_BOUNDS: Bounds = Bounds {
    minimum: 1,
    maximum: USAGE_KEY_PAGE_MAX,
};

const MODEL_TOP_KEYS_BOUNDS: Bounds = Bounds {
    minimum: 1,
    maximum: USAGE_MODEL_TOP_KEYS_MAX,
};

const CACHE_LEAKAGE_BOUNDS: Bounds = Bounds {
    minimum: 1,
    maximum: USAGE_CACHE_LEAKAGE_KEYS_MAX,
};

struct Bounds {
    minimum: i64,
    maximum: i64,
}

// The report a route serves; the path it answers and the operation it logs under are fixed per route
#[derive(Clone, Copy)]
pub(crate) enum ReportKind {
    KeyPage,
    ModelTopKeys,
    CacheLeakage,
}

impl ReportKind {
    pub(super) const fn failure_line(self) -> FailureLine {
        match self {
            Self::KeyPage => FailureLine::KeyPage,
            Self::ModelTopKeys => FailureLine::ModelTopKeys,
            Self::CacheLeakage => FailureLine::CacheLeakage,
        }
    }
}

// The parameters each report adds to the entity query, decoded together so one 422 carries every issue
pub(crate) enum ReportParams {
    KeyPage {
        offset: i64,
        limit: i64,
    },
    ModelTopKeys {
        model_group: String,
        by_model_group: bool,
        limit: i64,
    },
    CacheLeakage {
        limit: i64,
    },
}

pub(crate) struct DecodedReport {
    pub(crate) query: EntityQuery,
    pub(crate) params: ReportParams,
    pub(crate) issues: Vec<QueryIssue>,
}

pub(crate) fn decode_report(
    kind: ReportKind,
    resolver: &EntityScopeResolver,
    raw: Option<&str>,
) -> DecodedReport {
    let values = raw_values(raw);
    let mut issues = Vec::new();
    let query = entity_query(resolver.entity, &values, &mut issues);
    let params = match kind {
        ReportKind::KeyPage => ReportParams::KeyPage {
            offset: bounded_integer(&values, "offset", 0, &OFFSET_BOUNDS, &mut issues),
            limit: bounded_integer(
                &values,
                "limit",
                KEY_PAGE_DEFAULT,
                &KEY_PAGE_BOUNDS,
                &mut issues,
            ),
        },
        ReportKind::ModelTopKeys => ReportParams::ModelTopKeys {
            model_group: read_model_group(&values, &mut issues),
            by_model_group: flag(&values, "by_model_group", true, &mut issues),
            limit: bounded_integer(
                &values,
                "limit",
                MODEL_TOP_KEYS_DEFAULT,
                &MODEL_TOP_KEYS_BOUNDS,
                &mut issues,
            ),
        },
        ReportKind::CacheLeakage => ReportParams::CacheLeakage {
            limit: bounded_integer(
                &values,
                "limit",
                CACHE_LEAKAGE_DEFAULT,
                &CACHE_LEAKAGE_BOUNDS,
                &mut issues,
            ),
        },
    };
    DecodedReport {
        query,
        params,
        issues,
    }
}

fn raw_values(raw: Option<&str>) -> BTreeMap<String, String> {
    // Starlette's QueryParams keeps the last value of a repeated parameter, so only that one is validated
    let encoded = raw.unwrap_or_default();
    let pairs = form_urlencoded::parse(encoded.as_bytes());
    pairs.into_owned().collect()
}

fn read_model_group(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> String {
    let Some(requested) = values.get("model_group") else {
        issues.push(issue("missing", "model_group", REQUIRED_MESSAGE));
        return String::new();
    };
    if requested.is_empty() {
        issues.push(issue("string_too_short", "model_group", SHORT_MESSAGE));
    }
    requested.clone()
}

fn bounded_integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    default: i64,
    bounds: &Bounds,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let value = integer(values, name, issues).unwrap_or(default);
    if value < bounds.minimum {
        let minimum = bounds.minimum;
        issues.push(issue(
            "greater_than_equal",
            name,
            &format!("Input should be greater than or equal to {minimum}"),
        ));
    }
    if value > bounds.maximum {
        let maximum = bounds.maximum;
        issues.push(issue(
            "less_than_equal",
            name,
            &format!("Input should be less than or equal to {maximum}"),
        ));
    }
    value
}
