use std::collections::BTreeMap;

use betterlite_core::api::claude_skill_read::Pagination;
use betterlite_core::api::claude_skill_write::Routing;
use betterlite_core::skills::search::{DEFAULT_SKILL_SEARCH_TOP_K, MAX_SKILL_SEARCH_TOP_K};
use betterlite_server_management::user_activity::query::{INT_MESSAGE, QueryIssue, issue};
use form_urlencoded::parse;

use super::ReadError;
use crate::spend::totals::query::{ParsedInteger, parse_pydantic_integer};

pub(super) struct Parameters {
    pub(super) routing: Routing,
    values: BTreeMap<String, String>,
}

pub(super) struct Listing {
    pub(super) query: Option<String>,
    pub(super) top_k: usize,
    pub(super) page: Pagination,
}

impl Parameters {
    pub(super) fn decode(raw: &str) -> Self {
        let mut values: BTreeMap<_, _> = parse(raw.as_bytes()).into_owned().collect();
        let routing = Routing {
            model: values.remove("model"),
            custom_llm_provider: values.remove("custom_llm_provider"),
        };
        Self { routing, values }
    }

    pub(super) fn listing(&mut self) -> Result<Listing, ReadError> {
        let mut issues = Vec::new();
        let limit = self.values.get("limit").and_then(|text| {
            let number = parse_pydantic_integer(text).value();
            if number.is_none() {
                issues.push(issue("int_parsing", "limit", INT_MESSAGE));
            }
            number
        });
        let query = self.values.remove("query");
        if query.as_deref() == Some("") {
            issues.push(issue(
                "string_too_short",
                "query",
                "String should have at least 1 character",
            ));
        }
        let top_k = top_k(self.values.get("top_k").map(String::as_str), &mut issues);
        if !issues.is_empty() {
            return Err(ReadError::Query(issues));
        }
        let page = Pagination {
            limit: limit.unwrap_or(10),
            after_id: self.values.remove("after_id"),
            before_id: self.values.remove("before_id"),
        };
        Ok(Listing { query, top_k, page })
    }
}

fn top_k(text: Option<&str>, issues: &mut Vec<QueryIssue>) -> usize {
    let Some(value) = text else {
        return DEFAULT_SKILL_SEARCH_TOP_K;
    };
    let problem = match parse_pydantic_integer(value) {
        ParsedInteger::Invalid => issue("int_parsing", "top_k", INT_MESSAGE),
        ParsedInteger::BelowSignedRange | ParsedInteger::Value(..=0) => issue(
            "greater_than_equal",
            "top_k",
            "Input should be greater than or equal to 1",
        ),
        positive @ (ParsedInteger::Value(_) | ParsedInteger::AboveSignedRange) => {
            let count = positive
                .value()
                .and_then(|number| usize::try_from(number).ok());
            if let Some(valid) = count.filter(|number| *number <= MAX_SKILL_SEARCH_TOP_K) {
                return valid;
            }
            issue(
                "less_than_equal",
                "top_k",
                "Input should be less than or equal to 100",
            )
        }
    };
    issues.push(problem);
    DEFAULT_SKILL_SEARCH_TOP_K
}
