use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub(super) mod date;
use self::date::datetime;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    #[default]
    All,
    Injected,
    Hits,
}

#[derive(Debug)]
pub struct RequestsQuery {
    pub start_date: DateTime<Utc>,
    pub end_date: DateTime<Utc>,
    pub page_size: u16,
    pub filter: Filter,
    pub cursor_start_time: Option<DateTime<Utc>>,
    pub cursor_request_id: Option<String>,
}

pub fn decode_requests_query(raw: &[u8]) -> Result<RequestsQuery, BodyError> {
    if raw.len() > 0x0001_0000 {
        return Err(BodyError::value_error(
            &["query", "query"],
            "Query exceeds 65536 bytes".to_owned(),
        ));
    }
    let mut fields = decode_list_query(raw).last_value;
    let start_date = datetime(fields.remove("start_date").as_deref(), "start_date")?;
    let end_date = datetime(fields.remove("end_date").as_deref(), "end_date")?;
    let page_size = fields
        .remove("page_size")
        .map_or(Ok(50), |text| parse_page_size(&text))?;
    let filter = parse_filter(fields.remove("filter").as_deref())?;
    let (cursor_start_time, cursor_request_id) = cursor(&mut fields)?;
    Ok(RequestsQuery {
        start_date,
        end_date,
        page_size,
        filter,
        cursor_start_time,
        cursor_request_id,
    })
}

fn parse_page_size(text: &str) -> Result<u16, BodyError> {
    text.parse::<u16>()
        .ok()
        .filter(|size| (1..=100).contains(size))
        .ok_or_else(|| {
            BodyError::value_error(
                &["query", "page_size"],
                "Expected an integer from 1 to 100".to_owned(),
            )
        })
}

fn parse_filter(value: Option<&str>) -> Result<Filter, BodyError> {
    match value {
        None | Some("all") => Ok(Filter::All),
        Some("injected") => Ok(Filter::Injected),
        Some("hits") => Ok(Filter::Hits),
        Some(_) => Err(BodyError::value_error(
            &["query", "filter"],
            "Expected all, injected or hits".to_owned(),
        )),
    }
}

fn cursor(
    fields: &mut BTreeMap<String, String>,
) -> Result<(Option<DateTime<Utc>>, Option<String>), BodyError> {
    let cursor_start_time = fields
        .remove("cursor_start_time")
        .map(|text| datetime(Some(&text), "cursor_start_time"))
        .transpose()?;
    let cursor_request_id = fields.remove("cursor_request_id");
    if cursor_request_id.as_ref().is_some_and(String::is_empty) {
        return Err(BodyError::value_error(
            &["query", "cursor_request_id"],
            "Expected a non-empty string".to_owned(),
        ));
    }
    if let Some(name) = fields.keys().next() {
        return Err(BodyError::value_error(
            &["query", name],
            "Unknown query parameter".to_owned(),
        ));
    }
    Ok((cursor_start_time, cursor_request_id))
}
