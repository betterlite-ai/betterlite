use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/utils/token_counter", "token_counter"),
    (
        "GET",
        "/utils/supported_openai_params",
        "supported_openai_params",
    ),
    ("GET", "/utils/model_info", "model_info_lookup"),
    ("POST", "/utils/transform_request", "transform_request"),
];
