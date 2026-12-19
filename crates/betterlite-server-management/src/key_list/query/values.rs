use super::{
    ALIASES_DEFAULT_SIZE, LIST_DEFAULT_PAGE, LIST_DEFAULT_SIZE, MAX_PAGE_SIZE, QueryIssue,
};

pub(super) const INT_PARSING: &str =
    "Input should be a valid integer, unable to parse string as an integer";
pub(super) const BOOL_PARSING: &str = "Input should be a valid boolean, unable to interpret input";

#[derive(Clone, Copy)]
pub struct IntegerBounds {
    pub name: &'static str,
    pub default: i64,
    pub minimum: i64,
    pub maximum: i64,
}

pub(super) const PAGE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "page",
    default: LIST_DEFAULT_PAGE,
    minimum: 1,
    maximum: i64::MAX,
};

pub(super) const LIST_SIZE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "size",
    default: LIST_DEFAULT_SIZE,
    minimum: 1,
    maximum: MAX_PAGE_SIZE,
};

pub(super) const ALIASES_SIZE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "size",
    default: ALIASES_DEFAULT_SIZE,
    minimum: 1,
    maximum: MAX_PAGE_SIZE,
};

// the declared int type rejects a string that is not an integer, where pydantic's coercion would not
#[must_use]
pub fn integer_param(
    raw: Option<&str>,
    bounds: IntegerBounds,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let Some(text) = raw else {
        return bounds.default;
    };
    let Ok(value) = text.parse::<i64>() else {
        issues.push(issue("int_parsing", bounds.name, INT_PARSING));
        return bounds.default;
    };
    if value < bounds.minimum {
        let msg = format!(
            "Input should be greater than or equal to {}",
            bounds.minimum
        );
        issues.push(issue("greater_than_equal", bounds.name, &msg));
        return bounds.default;
    }
    if value > bounds.maximum {
        let msg = format!("Input should be less than or equal to {}", bounds.maximum);
        issues.push(issue("less_than_equal", bounds.name, &msg));
        return bounds.default;
    }
    value
}

pub(super) fn issue(kind: &'static str, name: &'static str, msg: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: String::from(msg),
    }
}
