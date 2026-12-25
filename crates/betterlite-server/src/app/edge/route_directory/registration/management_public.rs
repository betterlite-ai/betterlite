use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/.well-known/litellm-ui-config", "get_ui_config"),
    (
        "GET",
        "/litellm/.well-known/litellm-ui-config",
        "get_ui_config",
    ),
    ("GET", "/fallback/login", "fallback_login"),
];
