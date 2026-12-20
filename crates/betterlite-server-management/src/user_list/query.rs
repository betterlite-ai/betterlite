use std::collections::BTreeMap;

use betterlite_error::envelope::DetailBody;

use crate::key_list::query::QueryIssue;
use crate::key_list::query::values::{IntegerBounds, integer_param};
use crate::list_api::plan::query::decode_list_query;
use crate::team_lists::params::pydantic_integer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserListQuery {
    pub role: Option<String>,
    pub user_ids: Option<String>,
    pub sso_user_ids: Option<String>,
    pub user_email: Option<String>,
    pub search: Option<String>,
    pub team: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub sort_by: Option<String>,
    pub sort_order: String,
    pub organization_ids: Option<String>,
}

const PAGE: IntegerBounds = IntegerBounds {
    name: "page",
    default: 1,
    minimum: 1,
    maximum: i64::MAX,
};
const SIZE: IntegerBounds = IntegerBounds {
    name: "page_size",
    default: 25,
    minimum: 1,
    maximum: 100,
};

pub fn decode_user_list_query(raw: &[u8]) -> Result<UserListQuery, DetailBody<Vec<QueryIssue>>> {
    let values = query_values(raw);
    let mut detail = Vec::new();
    let page = integer_param(values.get("page").map(String::as_str), PAGE, &mut detail);
    let page_size = integer_param(
        values.get("page_size").map(String::as_str),
        SIZE,
        &mut detail,
    );
    if !detail.is_empty() {
        return Err(DetailBody { detail });
    }
    Ok(UserListQuery {
        role: values.get("role").cloned(),
        user_ids: values.get("user_ids").cloned(),
        sso_user_ids: values.get("sso_user_ids").cloned(),
        user_email: values.get("user_email").cloned(),
        search: values.get("search").cloned(),
        team: values.get("team").cloned(),
        page,
        page_size,
        sort_by: values.get("sort_by").cloned(),
        sort_order: values
            .get("sort_order")
            .cloned()
            .unwrap_or_else(|| String::from("asc")),
        organization_ids: values.get("organization_ids").cloned(),
    })
}

fn query_values(raw: &[u8]) -> BTreeMap<String, String> {
    let mut values = decode_list_query(raw).last_value;
    for field in ["page", "page_size"] {
        if let Some(integer) = values.get(field).and_then(|text| pydantic_integer(text)) {
            values.insert(field.to_owned(), integer.to_string());
        }
    }
    values
}
