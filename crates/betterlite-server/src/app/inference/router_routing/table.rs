// the route types route_request hands the router's call type table, each under the call type router.py registers for it
const TABLE_CALL_TYPES: [(&str, &str); 5] = [
    ("aget_responses", "aget_responses"),
    ("adelete_responses", "adelete_responses"),
    ("acancel_responses", "acancel_responses"),
    ("alist_input_items", "alist_input_items"),
    ("amoderation", "moderation"),
];

#[must_use]
pub(crate) fn table_call_type(route_type: &str) -> Option<&'static str> {
    TABLE_CALL_TYPES
        .into_iter()
        .find(|(route, _call_type)| *route == route_type)
        .map(|(_route, call_type)| call_type)
}
