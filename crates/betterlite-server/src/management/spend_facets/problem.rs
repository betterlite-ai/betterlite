use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::management_envelopes::ProblemDetail;

use super::query::Column;

const PROBLEM_TYPE_BASE: &str = "urn:litellm:error:";

// while the source raises the same problem inside its try block, the facet keeps these two identifiers
pub(super) fn database_not_connected() -> ProblemDetail {
    ProblemDetail {
        r#type: format!("{PROBLEM_TYPE_BASE}database-not-connected"),
        title: "Database not connected".to_owned(),
        status: 503,
        detail: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        allowed: None,
    }
}

pub(super) fn internal(column: Column) -> ProblemDetail {
    ProblemDetail {
        r#type: format!("{PROBLEM_TYPE_BASE}internal-server-error"),
        title: "Internal server error".to_owned(),
        status: 500,
        detail: column.failure_detail().to_owned(),
        allowed: None,
    }
}
