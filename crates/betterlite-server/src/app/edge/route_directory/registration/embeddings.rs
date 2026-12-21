use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/embeddings", "embeddings"),
    ("POST", "/v1/embeddings", "embeddings"),
    ("POST", "/engines/{model}/embeddings", "embeddings"),
    (
        "POST",
        "/openai/deployments/{model}/embeddings",
        "embeddings",
    ),
];
