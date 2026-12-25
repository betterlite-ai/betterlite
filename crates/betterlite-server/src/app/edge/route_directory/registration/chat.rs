use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/chat/completions", "chat_completion"),
    ("POST", "/v1/chat/completions", "chat_completion"),
    (
        "POST",
        "/engines/{model}/chat/completions",
        "chat_completion",
    ),
    (
        "POST",
        "/openai/deployments/{model}/chat/completions",
        "chat_completion",
    ),
];
