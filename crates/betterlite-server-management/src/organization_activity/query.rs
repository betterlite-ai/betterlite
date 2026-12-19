use std::collections::BTreeMap;

use super::OrganizationActivityQuery;

// FastAPI's defaults for the route's own pagination parameters, once the route has parsed their text
#[must_use]
pub fn decode(
    values: &BTreeMap<String, String>,
    page: Option<i64>,
    page_size: Option<i64>,
) -> OrganizationActivityQuery {
    OrganizationActivityQuery {
        organization_ids: values.get("organization_ids").cloned(),
        exclude_organization_ids: values.get("exclude_organization_ids").cloned(),
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key: values.get("api_key").cloned(),
        page: page.unwrap_or(1_i64),
        page_size: page_size.unwrap_or(10_i64),
    }
}
