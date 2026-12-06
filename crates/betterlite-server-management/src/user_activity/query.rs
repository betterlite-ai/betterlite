use form_urlencoded::parse;
use serde::Serialize;

const PAGE: i64 = 1;
const PAGE_SIZE: i64 = 50;
const PAGE_SIZE_LIMIT: i64 = 1000;
const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserActivityQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key_hash: Option<String>,
    pub user_id: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub timezone: Option<i64>,
    pub include_current_utc_day: bool,
}

// LiteLLM's RequestValidationError handler sends only type, loc and msg
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryIssues(pub Vec<QueryIssue>);

impl UserActivityQuery {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            start_date: None,
            end_date: None,
            model: None,
            api_key_hash: None,
            user_id: None,
            page: PAGE,
            page_size: PAGE_SIZE,
            timezone: None,
            include_current_utc_day: false,
        }
    }
}

pub fn decode(raw_query: Option<&str>) -> Result<UserActivityQuery, QueryIssues> {
    let mut query = UserActivityQuery::new();
    let mut issues = Vec::new();
    for (key, value) in parse(raw_query.unwrap_or_default().as_bytes()) {
        let value = value.into_owned();
        match key.as_ref() {
            "start_date" => query.start_date = Some(value),
            "end_date" => query.end_date = Some(value),
            "model" => query.model = Some(value),
            "api_key" => query.api_key_hash = Some(value),
            "user_id" => query.user_id = Some(value),
            "page" => query.page = integer(&mut issues, "page", &value).unwrap_or(query.page),
            "page_size" => {
                query.page_size =
                    integer(&mut issues, "page_size", &value).unwrap_or(query.page_size);
            }
            "timezone" => query.timezone = integer(&mut issues, "timezone", &value),
            "include_current_utc_day" => match boolean(&value) {
                Some(flag) => query.include_current_utc_day = flag,
                None => issues.push(issue(
                    "bool_parsing",
                    "include_current_utc_day",
                    BOOL_MESSAGE,
                )),
            },
            _ => {}
        }
    }
    if query.page < 1 {
        issues.push(issue(
            "greater_than_equal",
            "page",
            "Input should be greater than or equal to 1",
        ));
    }
    if query.page_size < 1 {
        issues.push(issue(
            "greater_than_equal",
            "page_size",
            "Input should be greater than or equal to 1",
        ));
    } else if query.page_size > PAGE_SIZE_LIMIT {
        issues.push(issue(
            "less_than_equal",
            "page_size",
            "Input should be less than or equal to 1000",
        ));
    }
    if issues.is_empty() {
        Ok(query)
    } else {
        Err(QueryIssues(issues))
    }
}

fn integer(issues: &mut Vec<QueryIssue>, name: &'static str, value: &str) -> Option<i64> {
    match value.trim().parse::<i64>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            issues.push(issue("int_parsing", name, INT_MESSAGE));
            None
        }
    }
}

fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        // ast-grep-ignore: no-python-habits - pydantic's bool_parsing spells out these literals; betterlite_env::flag drops t, f, y and n and reads an empty value as unset
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        // ast-grep-ignore: no-python-habits - the same bool_parsing list for true values
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        _ => None,
    }
}

fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: message.to_owned(),
    }
}
