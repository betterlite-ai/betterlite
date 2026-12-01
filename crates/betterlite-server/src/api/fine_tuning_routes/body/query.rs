use std::collections::BTreeMap;

use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use thiserror::Error;

use super::{INTEGER_PARSING_MESSAGE, Issue, READ_LITERAL_MESSAGE, issue, validation_response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadProvider {
    OpenAi,
    Azure,
}

impl ReadProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Azure => "azure",
        }
    }

    const fn parse(text: &str) -> Option<Self> {
        match text {
            "openai" => Some(Self::OpenAi),
            "azure" => Some(Self::Azure),
            _unknown => None,
        }
    }
}

#[derive(Debug, Error)]
#[error("a query parameter failed validation")]
pub(crate) struct QueryError {
    issues: Vec<Issue>,
}

pub(crate) struct ListQuery {
    pub(crate) custom_llm_provider: Option<ReadProvider>,
    pub(crate) target_model_names: Option<String>,
    pub(crate) after: Option<String>,
    pub(crate) limit: Option<i64>,
}

pub(crate) fn list_query(uri: &Uri) -> Result<ListQuery, QueryError> {
    let values = uri_values(uri);
    let mut issues: Vec<Issue> = Vec::new();
    let custom_llm_provider = provider_value(
        values.get("custom_llm_provider").map(String::as_str),
        &mut issues,
    );
    let limit = limit_value(values.get("limit").map(String::as_str), &mut issues);
    if !issues.is_empty() {
        return Err(QueryError { issues });
    }
    Ok(ListQuery {
        custom_llm_provider,
        target_model_names: values.get("target_model_names").cloned(),
        after: values.get("after").cloned(),
        limit,
    })
}

pub(crate) fn retrieve_query(uri: &Uri) -> Result<Option<ReadProvider>, QueryError> {
    let values = uri_values(uri);
    let mut issues: Vec<Issue> = Vec::new();
    let provider = provider_value(
        values.get("custom_llm_provider").map(String::as_str),
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(QueryError { issues });
    }
    Ok(provider)
}

fn uri_values(uri: &Uri) -> BTreeMap<String, String> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn provider_value(raw: Option<&str>, issues: &mut Vec<Issue>) -> Option<ReadProvider> {
    let Some(text) = raw else {
        return None;
    };
    match ReadProvider::parse(text) {
        Some(provider) => Some(provider),
        None => {
            issues.push(issue(
                "literal_error",
                &["query", "custom_llm_provider"],
                READ_LITERAL_MESSAGE,
            ));
            None
        }
    }
}

fn limit_value(raw: Option<&str>, issues: &mut Vec<Issue>) -> Option<i64> {
    let Some(text) = raw else {
        return None;
    };
    match text.parse::<i64>() {
        Ok(limit) => Some(limit),
        Err(_invalid) => {
            issues.push(issue(
                "int_parsing",
                &["query", "limit"],
                INTEGER_PARSING_MESSAGE,
            ));
            None
        }
    }
}

impl IntoResponse for QueryError {
    fn into_response(self) -> Response {
        validation_response(self.issues)
    }
}
