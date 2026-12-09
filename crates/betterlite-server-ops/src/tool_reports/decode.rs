use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::list_api::plan::query::{DecodedQuery, decode_list_query};

// One fuzz input reaches both decoders a report request feeds: the query bytes and a stored JSON value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedReportBytes {
    pub query: DecodedQuery,
    pub snippet: Option<JsonData>,
}

#[must_use]
pub fn decode_tool_report(bytes: &[u8]) -> DecodedReportBytes {
    DecodedReportBytes {
        query: decode_list_query(bytes),
        snippet: decode_stored_snippet(bytes),
    }
}

// The column comes back as JSONB text; a value Postgres cannot hold leaves the field empty.
#[must_use]
pub(crate) fn decode_stored_snippet(bytes: &[u8]) -> Option<JsonData> {
    match serde_json::from_slice::<JsonData>(bytes) {
        Ok(value) => Some(value),
        Err(_) => None,
    }
}
