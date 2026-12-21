use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/cost/estimate", "estimate_cost"),
    (
        "POST",
        "/compliance/eu-ai-act",
        "check_eu_ai_act_compliance",
    ),
    ("POST", "/compliance/gdpr", "check_gdpr_compliance"),
    ("POST", "/fallback", "create_fallback"),
    ("GET", "/fallback/{model}", "get_fallback"),
    ("DELETE", "/fallback/{model}", "delete_fallback"),
];
