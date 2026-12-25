use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/models", "model_list"),
    ("GET", "/v1/models", "model_list"),
    ("GET", "/models/{model_id}", "model_info"),
    ("GET", "/v1/models/{model_id}", "model_info"),
];
