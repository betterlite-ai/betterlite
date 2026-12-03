use super::body::{InputRefusal, Issue};

const USER_ID: &str = "user_id";
const TOO_SHORT: &str = "String should have at least 1 character";

// FastAPI reads a scalar query parameter as its last value and enforces min_length before the handler
pub(crate) fn query_user_id(raw: Option<&str>) -> Result<Option<String>, InputRefusal> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut found: Option<String> = None;
    for (name, value) in form_urlencoded::parse(raw.as_bytes()) {
        if name.as_ref() == USER_ID {
            found = Some(value.into_owned());
        }
    }
    if found.as_deref().is_some_and(str::is_empty) {
        return Err(InputRefusal::Validation(vec![Issue {
            kind: "string_too_short",
            loc: vec![String::from("query"), String::from(USER_ID)],
            msg: TOO_SHORT,
        }]));
    }
    Ok(found)
}
