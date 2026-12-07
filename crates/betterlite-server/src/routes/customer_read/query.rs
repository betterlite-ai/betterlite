use std::collections::BTreeMap;

use betterlite_server_management::customer_read::CustomerDailyActivityQuery;
use betterlite_server_management::customer_read::query::{CustomerQueryError, QueryIssue};
use betterlite_server_management::list_api::plan::query::decode_list_query;

use crate::spend::totals::query::{ParsedInteger, parse_pydantic_integer};

const PAGE_PARAM: &str = "page";
const PAGE_SIZE_PARAM: &str = "page_size";

// get_customer_daily_activity's query: FastAPI's defaults, both pagination parameters validated first
pub(super) fn decode_activity(
    raw_query: Option<&str>,
) -> Result<CustomerDailyActivityQuery, CustomerQueryError> {
    let values = decode_list_query(raw_query.unwrap_or_default().as_bytes()).last_value;
    let defaults = CustomerDailyActivityQuery::default();
    let mut issues = Vec::new();
    let page = pagination(&values, PAGE_PARAM, defaults.page, &mut issues);
    let page_size = pagination(&values, PAGE_SIZE_PARAM, defaults.page_size, &mut issues);
    if !issues.is_empty() {
        return Err(CustomerQueryError::from_issues(issues));
    }
    Ok(CustomerDailyActivityQuery {
        end_user_ids: values.get("end_user_ids").cloned(),
        exclude_end_user_ids: values.get("exclude_end_user_ids").cloned(),
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key: values.get("api_key").cloned(),
        page,
        page_size,
    })
}

fn pagination(
    values: &BTreeMap<String, String>,
    parameter: &'static str,
    fallback: i64,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let Some(text) = values.get(parameter) else {
        return fallback;
    };
    match parse_pydantic_integer(text) {
        ParsedInteger::Value(page) => page,
        ParsedInteger::AboveSignedRange
        | ParsedInteger::BelowSignedRange
        | ParsedInteger::Invalid => {
            issues.push(QueryIssue::integer(parameter, text));
            fallback
        }
    }
}
