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

    fn parse(text: &str) -> Option<Self> {
        match text {
            "openai" => Some(Self::OpenAi),
            "azure" => Some(Self::Azure),
            _unknown => None,
        }
    }
}

// each declared query parameter, with the pydantic issue text that doesn't fit it reports
trait Parameter: Sized {
    const NAME: &'static str;
    const KIND: &'static str;
    const MESSAGE: &'static str;

    fn from_text(text: &str) -> Option<Self>;
}

impl Parameter for ReadProvider {
    const NAME: &'static str = "custom_llm_provider";
    const KIND: &'static str = "literal_error";
    const MESSAGE: &'static str = READ_LITERAL_MESSAGE;

    fn from_text(text: &str) -> Option<Self> {
        Self::parse(text)
    }
}

impl Parameter for i64 {
    const NAME: &'static str = "limit";
    const KIND: &'static str = "int_parsing";
    const MESSAGE: &'static str = INTEGER_PARSING_MESSAGE;

    fn from_text(text: &str) -> Option<Self> {
        text.parse().ok()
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

#[derive(Clone, Copy)]
pub(crate) enum Scope {
    List,
    Retrieve,
}

pub(crate) fn decode_query(uri: &Uri, scope: Scope) -> Result<ListQuery, QueryError> {
    let values = uri_values(uri);
    let mut issues: Vec<Issue> = Vec::new();
    let custom_llm_provider = parameter_value::<ReadProvider>(
        values.get("custom_llm_provider").map(String::as_str),
        &mut issues,
    );
    let limit = match scope {
        Scope::List => parameter_value::<i64>(values.get("limit").map(String::as_str), &mut issues),
        Scope::Retrieve => None,
    };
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

fn uri_values(uri: &Uri) -> BTreeMap<String, String> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn parameter_value<T>(raw: Option<&str>, issues: &mut Vec<Issue>) -> Option<T>
where
    T: Parameter,
{
    let text = raw?;
    match T::from_text(text) {
        Some(value) => Some(value),
        None => {
            issues.push(issue(T::KIND, &["query", T::NAME], T::MESSAGE));
            None
        }
    }
}

impl IntoResponse for QueryError {
    fn into_response(self) -> Response {
        validation_response(self.issues)
    }
}
