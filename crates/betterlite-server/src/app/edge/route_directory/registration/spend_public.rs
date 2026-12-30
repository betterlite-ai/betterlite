use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/tag/distinct", "get_distinct_user_agent_tags"),
    ("GET", "/tag/dau", "get_daily_active_users"),
    ("GET", "/tag/wau", "get_weekly_active_users"),
    ("GET", "/tag/mau", "get_monthly_active_users"),
    ("GET", "/tag/summary", "get_tag_summary"),
    (
        "GET",
        "/tag/user-agent/per-user-analytics",
        "get_per_user_analytics",
    ),
];
