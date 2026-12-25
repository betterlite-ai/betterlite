use std::collections::BTreeMap;

const START_DATE_PARAM: &str = "start_date";
const END_DATE_PARAM: &str = "end_date";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActivityQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

// Starlette keeps the last value of a repeated scalar, and FastAPI reads both dates as plain strings
#[must_use]
pub fn decode_activity_query(raw: &[u8]) -> ActivityQuery {
    let mut values: BTreeMap<String, String> = form_urlencoded::parse(raw).into_owned().collect();
    ActivityQuery {
        start_date: values.remove(START_DATE_PARAM),
        end_date: values.remove(END_DATE_PARAM),
    }
}
