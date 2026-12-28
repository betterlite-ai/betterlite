use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/global/activity/cache_hits", "get_global_activity"),
    (
        "GET",
        "/gateway/daily/activity",
        "get_gateway_daily_activity",
    ),
];
